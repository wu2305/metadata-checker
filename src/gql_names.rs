//! 查询里写错的名称。
//!
//! 引擎对图里没有的标签、边类型、属性不报错，只是查不到：写错一个字母，答案就成了
//! 「没有」。这里按契约表核对查询用到的名称，不认识的随结果一起报告，附上正确的写法。

use crate::graph_schema::{GraphSchema, schema, variant_name};
use grafeo_adapters::query::gql::{
    self, BinaryOp, CallStatement, EdgePattern, Expression, LabelExpression, Literal, NodePattern,
    Pattern, QueryClause, QueryStatement, Statement,
};
use std::collections::BTreeSet;

/// 查询里图中不可能存在的名称，每个一条说明。解析不了的查询由引擎报错，这里不重复。
pub fn unknown_names(query: &str) -> Vec<String> {
    let Ok(statement) = gql::parse(query) else {
        return Vec::new();
    };
    let mut names = Names::default();
    names.statement(&statement);
    names.problems(schema())
}

/// 查询用到的名称。变量在 `MATCH` 里绑定的是节点还是边，决定属性到哪一边去找。
#[derive(Default)]
struct Names {
    labels: BTreeSet<String>,
    edge_types: BTreeSet<String>,
    node_types: BTreeSet<String>,
    nodes: BTreeSet<String>,
    edges: BTreeSet<String>,
    /// 直接写在节点、边花括号里的属性。
    node_properties: BTreeSet<String>,
    edge_properties: BTreeSet<String>,
    /// `变量.属性`。
    accesses: BTreeSet<(String, String)>,
}

impl Names {
    fn statement(&mut self, statement: &Statement) {
        match statement {
            Statement::Query(query) => self.query(query),
            Statement::CompositeQuery { left, right, .. } => {
                self.statement(left);
                self.statement(right);
            }
            Statement::Use { statement, .. }
            | Statement::Explain(statement)
            | Statement::Profile(statement) => self.statement(statement),
            Statement::Call(call) => self.call(call),
            // 只读入口不执行这些语句
            Statement::DataModification(_)
            | Statement::Schema(_)
            | Statement::SessionCommand(_) => {}
        }
    }

    fn query(&mut self, query: &QueryStatement) {
        for clause in &query.match_clauses {
            self.patterns(clause.patterns.iter().map(|aliased| &aliased.pattern));
        }
        for clause in &query.ordered_clauses {
            self.clause(clause);
        }
        for clause in &query.with_clauses {
            self.with(clause);
        }
        for clause in &query.unwind_clauses {
            self.expression(&clause.expression);
        }
        let filters = query.where_clause.iter().map(|clause| &clause.expression);
        let having = query.having_clause.iter().map(|clause| &clause.expression);
        let returns = &query.return_clause;
        let returned = returns.items.iter().map(|item| &item.expression);
        let order = returns.order_by.iter().flat_map(|order| &order.items);
        self.expressions(
            filters
                .chain(having)
                .chain(returned)
                .chain(&returns.group_by)
                .chain(order.map(|item| &item.expression)),
        );
    }

    fn clause(&mut self, clause: &QueryClause) {
        match clause {
            QueryClause::Match(clause) => {
                self.patterns(clause.patterns.iter().map(|aliased| &aliased.pattern));
            }
            QueryClause::Unwind(clause) | QueryClause::For(clause) => {
                self.expression(&clause.expression);
            }
            QueryClause::Let(bindings) => self.expressions(bindings.iter().map(|(_, value)| value)),
            QueryClause::With(clause) => self.with(clause),
            QueryClause::InlineCall {
                subquery, combined, ..
            } => {
                self.query(subquery);
                for (_, query) in combined {
                    self.query(query);
                }
            }
            QueryClause::CallProcedure(call) => self.call(call),
            QueryClause::Filter(clause) => self.expression(&clause.expression),
            QueryClause::OrderByAndPage(clause) => {
                let items = clause.order_by.iter().flat_map(|order| &order.items);
                self.expressions(items.map(|item| &item.expression));
            }
            // 写入和读文件由只读检查拒绝
            QueryClause::Create(_)
            | QueryClause::Delete(_)
            | QueryClause::Set(_)
            | QueryClause::Remove(_)
            | QueryClause::Merge(_)
            | QueryClause::LoadData(_)
            | QueryClause::Use(_) => {}
        }
    }

    fn with(&mut self, clause: &gql::WithClause) {
        self.expressions(clause.items.iter().map(|item| &item.expression));
        self.expressions(clause.let_bindings.iter().map(|(_, value)| value));
        self.expressions(clause.where_clause.iter().map(|filter| &filter.expression));
    }

    fn call(&mut self, call: &CallStatement) {
        self.expressions(&call.arguments);
        self.expressions(call.where_clause.iter().map(|filter| &filter.expression));
    }

    fn patterns<'q>(&mut self, patterns: impl IntoIterator<Item = &'q Pattern>) {
        for pattern in patterns {
            match pattern {
                Pattern::Node(node) => self.node(node),
                Pattern::Path(path) => {
                    self.node(&path.source);
                    for edge in &path.edges {
                        self.edge(edge);
                    }
                }
                Pattern::Quantified {
                    pattern,
                    where_clause,
                    anchors,
                    ..
                } => {
                    self.patterns([pattern.as_ref()]);
                    self.expressions(where_clause);
                    for node in [&anchors.source, &anchors.target].into_iter().flatten() {
                        self.node(node);
                    }
                }
                Pattern::Union(parts) | Pattern::MultisetUnion(parts) => self.patterns(parts),
            }
        }
    }

    fn node(&mut self, node: &NodePattern) {
        self.nodes.extend(node.variable.clone());
        self.labels.extend(node.labels.iter().cloned());
        self.expressions(&node.where_clause);
        if let Some(labels) = &node.label_expression {
            self.label_expression(labels);
        }
        for (name, value) in &node.properties {
            self.node_properties.insert(name.clone());
            self.expression(value);
            if name == "node_type" {
                self.node_type_values(value);
            }
        }
    }

    fn label_expression(&mut self, labels: &LabelExpression) {
        match labels {
            LabelExpression::Label(name) => {
                self.labels.insert(name.clone());
            }
            LabelExpression::Conjunction(parts) | LabelExpression::Disjunction(parts) => {
                for part in parts {
                    self.label_expression(part);
                }
            }
            LabelExpression::Negation(inner) | LabelExpression::Parenthesized(inner) => {
                self.label_expression(inner);
            }
            LabelExpression::Wildcard => {}
        }
    }

    fn edge(&mut self, edge: &EdgePattern) {
        self.edges.extend(edge.variable.clone());
        self.edge_types.extend(edge.types.iter().cloned());
        self.expressions(&edge.where_clause);
        for (name, value) in &edge.properties {
            self.edge_properties.insert(name.clone());
            self.expression(value);
        }
        self.node(&edge.target);
    }

    fn expressions<'q>(&mut self, expressions: impl IntoIterator<Item = &'q Expression>) {
        for expression in expressions {
            self.expression(expression);
        }
    }

    fn expression(&mut self, expression: &Expression) {
        match expression {
            Expression::Literal(_) | Expression::Variable(_) | Expression::Parameter(_) => {}
            Expression::PropertyAccess { variable, property } => {
                self.accesses.insert((variable.clone(), property.clone()));
            }
            Expression::Binary { left, op, right } => {
                self.expressions([left.as_ref(), right.as_ref()]);
                if matches!(op, BinaryOp::Eq | BinaryOp::Ne | BinaryOp::In) {
                    for (name, value) in [(left, right), (right, left)] {
                        if is_node_type(name) {
                            self.node_type_values(value);
                        }
                    }
                }
            }
            Expression::Unary { operand, .. } => self.expression(operand),
            Expression::FunctionCall { args, .. } | Expression::List(args) => {
                self.expressions(args);
            }
            Expression::Case {
                input,
                whens,
                else_clause,
            } => {
                self.expressions(input.as_deref());
                self.expressions(whens.iter().flat_map(|(when, then)| [when, then]));
                self.expressions(else_clause.as_deref());
            }
            Expression::ExistsSubquery { query }
            | Expression::CountSubquery { query }
            | Expression::ValueSubquery { query } => self.query(query),
            Expression::Map(entries) => self.expressions(entries.iter().map(|(_, value)| value)),
            Expression::IndexAccess { base, index } => {
                self.expressions([base.as_ref(), index.as_ref()]);
            }
            Expression::MapAccess { base, .. } => self.expression(base),
            Expression::SliceAccess { base, start, end } => {
                self.expression(base);
                self.expressions(start.as_deref());
                self.expressions(end.as_deref());
            }
            Expression::LetIn { bindings, body } => {
                self.expressions(bindings.iter().map(|(_, value)| value));
                self.expression(body);
            }
            Expression::ListComprehension {
                list_expr,
                filter_expr,
                map_expr,
                ..
            } => {
                self.expressions([list_expr.as_ref(), map_expr.as_ref()]);
                self.expressions(filter_expr.as_deref());
            }
            Expression::ListPredicate {
                list_expr,
                predicate,
                ..
            } => self.expressions([list_expr.as_ref(), predicate.as_ref()]),
            Expression::Reduce {
                initial,
                list,
                expression,
                ..
            } => self.expressions([initial.as_ref(), list.as_ref(), expression.as_ref()]),
        }
    }

    fn node_type_values(&mut self, value: &Expression) {
        match value {
            Expression::Literal(Literal::String(name)) => {
                self.node_types.insert(name.clone());
            }
            Expression::List(items) => {
                for item in items {
                    self.node_type_values(item);
                }
            }
            _ => {}
        }
    }

    fn problems(&self, schema: &GraphSchema) -> Vec<String> {
        let node_types: Vec<String> = schema
            .node_types
            .iter()
            .map(|row| variant_name(&row.node_type))
            .collect();
        let edge_types: Vec<String> = schema
            .edge_types
            .iter()
            .map(|row| variant_name(&row.edge_type))
            .collect();
        let labels = &schema.labels;
        let mut problems = Vec::new();

        for name in &self.labels {
            if name == labels.project_node || name == labels.internal_label {
                continue;
            }
            problems.push(match similar(name, &node_types) {
                Some(node_type) => format!(
                    "unknown label {name}: every project node has the label {}; write (n:{}) WHERE n.node_type = '{node_type}'",
                    labels.project_node, labels.project_node
                ),
                None => format!(
                    "unknown label {name}: project nodes have the label {}, index records {}",
                    labels.project_node, labels.internal_label
                ),
            });
        }
        for name in &self.edge_types {
            if !edge_types.contains(name) {
                problems.push(format!(
                    "unknown edge type {name}: {}",
                    correction(name, &edge_types)
                ));
            }
        }
        for name in &self.node_types {
            if !node_types.contains(name) {
                problems.push(format!(
                    "unknown node_type '{name}': {}",
                    correction(name, &node_types)
                ));
            }
        }
        for name in self.used_properties(&self.nodes, &self.node_properties) {
            let known = labels.node_properties.iter();
            let known: Vec<&str> = known.chain(labels.internal_properties).copied().collect();
            let in_meta = schema.node_types.iter().flat_map(|row| row.meta_keys);
            if !known.contains(&name) {
                let is_in_meta = in_meta.into_iter().any(|key| key.name == name);
                problems.push(property_problem("a node", name, &known, is_in_meta));
            }
        }
        for name in self.used_properties(&self.edges, &self.edge_properties) {
            let known = labels.edge_properties;
            let in_meta = schema.edge_types.iter().flat_map(|row| row.meta_keys);
            if !known.contains(&name) {
                let is_in_meta = in_meta.into_iter().any(|key| key.name == name);
                problems.push(property_problem("an edge", name, known, is_in_meta));
            }
        }
        problems
    }

    /// 只看肯定绑定在这一类上的变量：同名变量两边都有时说不清是哪个，不报。
    fn used_properties<'n>(
        &'n self,
        variables: &BTreeSet<String>,
        written: &'n BTreeSet<String>,
    ) -> BTreeSet<&'n str> {
        let is_ambiguous =
            |variable| self.nodes.contains(variable) && self.edges.contains(variable);
        let accessed = self
            .accesses
            .iter()
            .filter(|(variable, _)| variables.contains(variable) && !is_ambiguous(variable))
            .map(|(_, property)| property.as_str());
        accessed.chain(written.iter().map(String::as_str)).collect()
    }
}

fn is_node_type(expression: &Expression) -> bool {
    matches!(expression, Expression::PropertyAccess { property, .. } if property == "node_type")
}

fn property_problem(kind: &str, name: &str, known: &[&str], is_in_meta: bool) -> String {
    let problem = format!("{kind} has no property {name}, so it is null on every row");
    if is_in_meta {
        return format!(
            "{problem}: {name} is a key inside meta, which is JSON text; return meta, or filter with meta CONTAINS '\"{name}\":...'"
        );
    }
    format!("{problem}: its properties are {}", known.join(", "))
}

fn correction(name: &str, known: &[String]) -> String {
    match similar(name, known) {
        Some(similar) => format!("did you mean {similar}?"),
        None => format!("the known ones are {}", known.join(", ")),
    }
}

/// 只差大小写、下划线或复数的已知名称。
fn similar<'k>(name: &str, known: &'k [String]) -> Option<&'k str> {
    let plain = |name: &str| {
        let letters = name.replace('_', "").to_lowercase();
        letters.trim_end_matches('s').to_string()
    };
    let found = known.iter().find(|known| plain(known) == plain(name));
    found.map(String::as_str)
}
