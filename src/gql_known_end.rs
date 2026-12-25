//! 只读 GQL 的提速改写：已知的节点写在路径末端时，把路径倒过来写，从已知的一端查起。
//!
//! 引擎按书写顺序从路径的第一个节点展开。`(u)-[*1..3]->(m) WHERE m.id = '…'` 因此要从
//! 全部节点出发、最后才筛出 `m`，在十万节点的图上要好几秒；倒写成
//! `(m)<-[*1..3]-(u)` 只走 `m` 周围的边。
//!
//! # 为什么对任何图答案都不变
//!
//! 路径模式描述的是一组「节点、边交替」的走法。把节点次序倒过来、每条边的箭头反向，
//! 每条走法恰好对应它自己倒着读，一一对应：变量绑定到同样的节点和边，条数相同，标签、
//! 属性、边类型、步数上下限逐项不变。平行边、自环、环、缺失属性和重复的 id 都不影响
//! 这个对应，所以这里不依赖图的任何性质（包括 id 唯一）。
//!
//! 能看出「从哪一端读起」的写法一律不改写，见 [`parse_plain`]：
//! - 路径变量、多步边的变量（得到的列表会倒序）、最短路径等搜索前缀、`RETURN *`（列序）；
//! - 依赖行的先后的写法：`collect`、`WITH … LIMIT`、子查询、第二个 `MATCH`，以及 `min`、`max`
//!   （值的类型混杂、无法比较时，留下哪个看先后）；
//! - 可能报错的表达式（正则、算术）：求值的先后会决定报不报错。
//!
//! 还有一处要看答案才知道：引擎去重和分组时把 `1` 与 `1.0` 算作同一个值，显示先遇到的
//! 那个。所以属性列里出现数字、时间等值时，改用原查询的结果，见 [`TurnedQuery::settles`]。
//! 改写后的查询没跑成时同样执行原查询，报错也是原查询的。
//!
//! 最外层 `RETURN` 的 `LIMIT`、`SKIP` 是例外：没有 `ORDER BY`（或排序有并列）时，取到
//! 哪几行本来就没有规定，改写后可能是另外几行，行数不变。
//!
//! 改写后的文本会重新解析，必须恰好等于原查询倒过来的样子，其余部分一字不差；
//! 任何一项对不上就执行原查询。

use grafeo::{QueryResult, Session, Value};
use grafeo_adapters::query::gql::{
    self, BinaryOp, EdgeDirection, Expression, Literal, NodePattern, Pattern, QueryClause,
    ReturnClause, Statement, UnaryOp, WhereClause,
};
use std::collections::HashSet;

/// 执行查询；倒过来写更快、且能确认答案不变时走改写后的写法。
pub fn execute(session: &Session, query: &str) -> grafeo::Result<QueryResult> {
    if let Some(turned) = start_at_known_end(query)
        && let Ok(result) = session.execute(&turned.text)
        && turned.settles(&result)
    {
        return Ok(result);
    }
    session.execute(query)
}

/// 改写后的查询。
pub struct TurnedQuery {
    pub text: String,
    /// 每个返回列是不是计数、边类型，或整个节点、整条边：它们与先遇到哪一行无关。
    fixed_columns: Vec<bool>,
}

impl TurnedQuery {
    /// 答案里的值是否都只有一种写法，不会因为先遇到哪一行而显示成别的样子。
    fn settles(&self, result: &QueryResult) -> bool {
        result.rows().iter().all(|row| {
            row.iter()
                .zip(&self.fixed_columns)
                .all(|(value, is_fixed)| *is_fixed || has_one_form(value))
        })
    }
}

fn has_one_form(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => true,
        Value::List(items) => items.iter().all(has_one_form),
        _ => false,
    }
}

/// 倒过来写更快时返回改写后的查询；不需要或不能确认等价时返回 `None`。
pub fn start_at_known_end(query: &str) -> Option<TurnedQuery> {
    let plain = parse_plain(query)?;
    let (first, last) = (plain.path.nodes.first()?, plain.path.nodes.last()?);
    if plain.is_known(first) || !plain.is_known(last) {
        return None;
    }

    let turned = plain.path.reversed();
    let (start, end) = path_text(query)?;
    let rewritten = format!("{}{}{}", &query[..start], turned.to_gql(), &query[end..]);

    let check = parse_plain(&rewritten)?;
    if check.path != turned || check.rest() != plain.rest() {
        return None;
    }
    let fixed_columns = plain
        .returns
        .items
        .iter()
        .map(|item| {
            matches!(
                item.expression,
                Expression::FunctionCall { .. } | Expression::Variable(_)
            )
        })
        .collect();
    Some(TurnedQuery {
        text: rewritten,
        fixed_columns,
    })
}

/// `MATCH <一条路径> [WHERE …] RETURN …`，且只含与读取方向无关的写法。
struct PlainQuery {
    path: Path,
    filter: Option<WhereClause>,
    returns: ReturnClause,
}

#[derive(Clone, Debug, PartialEq)]
struct Path {
    nodes: Vec<Node>,
    /// `edges[i]` 连接 `nodes[i]` 与 `nodes[i + 1]`。
    edges: Vec<Edge>,
}

#[derive(Clone, Debug, PartialEq)]
struct Node {
    variable: Option<String>,
    labels: Vec<String>,
    /// 花括号里的条件，只接受文本值。
    properties: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq)]
struct Edge {
    variable: Option<String>,
    types: Vec<String>,
    direction: EdgeDirection,
    /// 多步边的步数上下限；单步边为 `None`。
    hops: Option<(u32, u32)>,
}

fn parse_plain(query: &str) -> Option<PlainQuery> {
    // 解析不了的查询交给引擎去报错。
    let Ok(Statement::Query(parsed)) = gql::parse(query) else {
        return None;
    };
    if parsed.having_clause.is_some() || parsed.where_clause.is_some() {
        return None;
    }
    let (clause, filter) = match parsed.ordered_clauses.as_slice() {
        [QueryClause::Match(clause)] => (clause, None),
        [QueryClause::Match(clause), QueryClause::Filter(filter)] => (clause, Some(filter)),
        _ => return None,
    };
    let [aliased] = clause.patterns.as_slice() else {
        return None;
    };
    let reads_from_one_end = clause.optional
        || clause.path_mode.is_some()
        || clause.search_prefix.is_some()
        || clause.match_mode.is_some()
        || aliased.alias.is_some()
        || aliased.path_function.is_some()
        || aliased.search_prefix.is_some()
        || aliased.path_mode.is_some()
        || aliased.keep.is_some();
    let Pattern::Path(pattern) = &aliased.pattern else {
        return None;
    };
    let returns = parsed.return_clause;
    if reads_from_one_end || returns.is_wildcard || returns.is_finish {
        return None;
    }

    let mut path = Path {
        nodes: vec![Node::from_pattern(&pattern.source)?],
        edges: Vec::new(),
    };
    for edge in &pattern.edges {
        let hops = match (edge.min_hops, edge.max_hops) {
            (None, None) => None,
            (Some(min), Some(max)) => Some((min, max)),
            _ => return None,
        };
        let lists_edges = hops.is_some() && edge.variable.is_some();
        if lists_edges
            || edge.questioned
            || edge.where_clause.is_some()
            || !edge.properties.is_empty()
        {
            return None;
        }
        path.edges.push(Edge {
            variable: edge.variable.clone(),
            types: edge.types.clone(),
            direction: edge.direction,
            hops,
        });
        path.nodes.push(Node::from_pattern(&edge.target)?);
    }
    if path.edges.is_empty() || path.repeats_a_variable() {
        return None;
    }

    let mut expressions: Vec<&Expression> =
        returns.items.iter().map(|item| &item.expression).collect();
    expressions.extend(filter.iter().map(|filter| &filter.expression));
    expressions.extend(&returns.group_by);
    expressions.extend(
        returns
            .order_by
            .iter()
            .flat_map(|order| order.items.iter().map(|item| &item.expression)),
    );
    expressions.extend([&returns.skip, &returns.limit].into_iter().flatten());
    if !expressions.into_iter().all(ignores_row_order) {
        return None;
    }
    Some(PlainQuery {
        path,
        filter: filter.cloned(),
        returns,
    })
}

/// 表达式的值只由所在的行（或整组行）决定，与行的先后无关，也不会报错。
fn ignores_row_order(expression: &Expression) -> bool {
    match expression {
        Expression::Literal(_) | Expression::Variable(_) | Expression::PropertyAccess { .. } => {
            true
        }
        Expression::List(items) => items.iter().all(ignores_row_order),
        Expression::Unary { op, operand } => {
            matches!(op, UnaryOp::Not | UnaryOp::IsNull | UnaryOp::IsNotNull)
                && ignores_row_order(operand)
        }
        Expression::Binary { left, op, right } => {
            matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::And
                    | BinaryOp::Or
                    | BinaryOp::In
                    | BinaryOp::Contains
                    | BinaryOp::StartsWith
                    | BinaryOp::EndsWith
            ) && ignores_row_order(left)
                && ignores_row_order(right)
        }
        Expression::FunctionCall { name, args, .. } => {
            ["count", "type"]
                .iter()
                .any(|allowed| name.eq_ignore_ascii_case(allowed))
                && args.iter().all(ignores_row_order)
        }
        _ => false,
    }
}

impl PlainQuery {
    /// 路径以外的全部内容。
    fn rest(&self) -> String {
        format!("{:?} {:?}", self.filter, self.returns)
    }

    /// 是否有一个等值条件把这个节点限定到少数几个。只影响快慢，判断错了答案也不变。
    fn is_known(&self, node: &Node) -> bool {
        let selective = |property: &str| property != "node_type";
        node.properties.iter().any(|(name, _)| selective(name))
            || node.variable.as_ref().is_some_and(|variable| {
                self.filter.iter().any(|filter| {
                    equality_conditions(&filter.expression)
                        .into_iter()
                        .any(|(of, property)| of == variable && selective(property))
                })
            })
    }
}

/// 必须成立的 `变量.属性 = 文本` 条件，以（变量，属性）列出。
fn equality_conditions(expression: &Expression) -> Vec<(&str, &str)> {
    let Expression::Binary { left, op, right } = expression else {
        return Vec::new();
    };
    match (op, left.as_ref(), right.as_ref()) {
        (BinaryOp::And, left, right) => {
            let mut found = equality_conditions(left);
            found.extend(equality_conditions(right));
            found
        }
        (
            BinaryOp::Eq,
            Expression::PropertyAccess { variable, property },
            Expression::Literal(Literal::String(_)),
        )
        | (
            BinaryOp::Eq,
            Expression::Literal(Literal::String(_)),
            Expression::PropertyAccess { variable, property },
        ) => vec![(variable, property)],
        _ => Vec::new(),
    }
}

impl Path {
    fn reversed(&self) -> Self {
        Self {
            nodes: self.nodes.iter().rev().cloned().collect(),
            edges: self
                .edges
                .iter()
                .rev()
                .map(|edge| Edge {
                    direction: match edge.direction {
                        EdgeDirection::Outgoing => EdgeDirection::Incoming,
                        EdgeDirection::Incoming => EdgeDirection::Outgoing,
                        EdgeDirection::Undirected => EdgeDirection::Undirected,
                    },
                    ..edge.clone()
                })
                .collect(),
        }
    }

    fn repeats_a_variable(&self) -> bool {
        let mut seen = HashSet::new();
        let nodes = self.nodes.iter().map(|node| &node.variable);
        let edges = self.edges.iter().map(|edge| &edge.variable);
        nodes.chain(edges).flatten().any(|name| !seen.insert(name))
    }

    /// 名字和文本按原样写出；含引号等需要转义的内容时，重新解析对不上，改写作废。
    fn to_gql(&self) -> String {
        let mut text = self.nodes[0].to_gql();
        for (edge, node) in self.edges.iter().zip(&self.nodes[1..]) {
            text.push_str(&edge.to_gql());
            text.push_str(&node.to_gql());
        }
        text
    }
}

impl Node {
    fn from_pattern(pattern: &NodePattern) -> Option<Self> {
        if pattern.label_expression.is_some() || pattern.where_clause.is_some() {
            return None;
        }
        let properties = pattern
            .properties
            .iter()
            .map(|(name, value)| match value {
                Expression::Literal(Literal::String(text)) => Some((name.clone(), text.clone())),
                _ => None,
            })
            .collect::<Option<_>>()?;
        Some(Self {
            variable: pattern.variable.clone(),
            labels: pattern.labels.clone(),
            properties,
        })
    }

    fn to_gql(&self) -> String {
        let mut text = format!("({}", self.variable.as_deref().unwrap_or_default());
        for label in &self.labels {
            text.push_str(&format!(":{label}"));
        }
        if !self.properties.is_empty() {
            let pairs: Vec<String> = self
                .properties
                .iter()
                .map(|(name, value)| format!("{name}: '{value}'"))
                .collect();
            text.push_str(&format!(" {{{}}}", pairs.join(", ")));
        }
        text.push(')');
        text
    }
}

impl Edge {
    fn to_gql(&self) -> String {
        let mut inner = self.variable.clone().unwrap_or_default();
        if !self.types.is_empty() {
            inner.push_str(&format!(":{}", self.types.join("|")));
        }
        if let Some((min, max)) = self.hops {
            inner.push_str(&format!("*{min}..{max}"));
        }
        match self.direction {
            EdgeDirection::Outgoing => format!("-[{inner}]->"),
            EdgeDirection::Incoming => format!("<-[{inner}]-"),
            EdgeDirection::Undirected => format!("-[{inner}]-"),
        }
    }
}

/// `MATCH` 后面那条路径在查询文本里的起止位置。解析器不记录节点和边的位置，这里按括号和
/// 引号找；找错的话重新解析对不上，改写作废。
fn path_text(query: &str) -> Option<(usize, usize)> {
    let start = query.find('(')?;
    let mut depth = 0_usize;
    let mut quote = None;
    let mut end = start;
    for (at, character) in query[start..].char_indices() {
        let after = start + at + character.len_utf8();
        match (quote, character) {
            (Some(open), _) => {
                if character == open {
                    quote = None;
                }
            }
            (None, '\'' | '"' | '`') if depth > 0 => quote = Some(character),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    end = after;
                }
            }
            (None, '-' | '<' | '>') => {}
            (None, _) if depth > 0 || character.is_whitespace() => {}
            (None, _) => break,
        }
    }
    Some((start, end))
}
