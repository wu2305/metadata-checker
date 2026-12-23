//! 从脚本文件取出名称：导入了谁、导出了哪些函数、`custom.ts` 把哪些函数绑定给哪些页面。

use super::ScriptKind;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, AssignmentTarget, CallExpression, Declaration, ExportDefaultDeclarationKind,
    Expression, Function, ImportOrExportKind, MemberExpression, ObjectPropertyKind, Program,
    Statement, VariableDeclaration,
};
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hasher;
use twox_hash::XxHash64;

/// 一个脚本文件。
#[derive(Debug, Clone)]
pub struct ScriptFile {
    /// 归一化的逻辑路径。
    pub path: String,
    pub kind: ScriptKind,
    pub content_hash: String,
    /// 语法读不懂时是原因；文件存在、能被调用，但其中的名称未知。
    pub facts: Result<ScriptFacts, String>,
}

impl ScriptFile {
    pub fn new(path: &str, kind: ScriptKind, content: &[u8]) -> Self {
        let mut hasher = XxHash64::default();
        hasher.write(content);
        Self {
            path: path.replace('\\', "/"),
            kind,
            content_hash: format!("{:x}", hasher.finish()),
            facts: std::str::from_utf8(content)
                .map_err(|error| format!("invalid UTF-8: {error}"))
                .and_then(|text| parse_facts(kind, text)),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptFacts {
    /// 导入写法，按出现顺序；不含只导入类型的语句。
    pub imports: Vec<String>,
    /// 导出的函数、常量名。
    pub exports: BTreeSet<String>,
    /// 还有名称列不出来的导出（`export *`、`module.exports = ...`）。
    pub open_exports: bool,
    /// 数据流按名称调用的函数（见 [`DATAFLOW_HOOKS`]）；平台不要求导出。
    pub dataflow_hooks: BTreeSet<String>,
    /// 前端：`CustomJS` 的每个键所带的 `CustomActions`。
    pub bindings: BTreeMap<String, PageBinding>,
    /// 前端：`CustomJS` 不全是对象字面量，可能还有别的键。
    pub open_bindings: bool,
    /// 前端：文件在 `CustomJS` 之外直接导出的 `CustomActions`，对加载它的每个页面兜底。
    pub fallback: Option<PageBinding>,
}

/// 数据流的脚本节点按名称调用的函数：前两个取数（先找第一个），后两个描述结果的结构。
pub const DATAFLOW_HOOKS: [&str; 4] = [
    "onProcessScriptNode",
    "onProcessData",
    "onProcessFields",
    "getReturnType",
];

/// `CustomJS` 里一个键提供的动作函数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageBinding {
    pub functions: BTreeSet<String>,
    /// 还有名称列不出来的函数（来自其他文件，或由表达式算出）。
    pub open: bool,
}

/// 解析脚本并取出名称。
///
/// # Errors
///
/// 语法错误时返回原因，不返回半份结果。
pub fn parse_facts(kind: ScriptKind, text: &str) -> Result<ScriptFacts, String> {
    /// 逐处改写的上限，防止改写没有让解析前进时一直循环。
    const MAX_REPAIRS: usize = 64;

    let mut text = text.to_string();
    for _ in 0..MAX_REPAIRS {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, &text, SourceType::ts()).parse();
        let Some(error) = parsed.diagnostics.errors().next() else {
            return Ok(read_program(kind, &parsed.program));
        };
        let repaired = error.labels.first().and_then(|label| {
            let start = usize::try_from(label.offset()).ok()?;
            let end = start.checked_add(usize::try_from(label.len()).ok()?)?;
            plain_member_access(&text, start, end)
        });
        match repaired {
            Some(repaired) => text = repaired,
            None => return Err(error.message.to_string()),
        }
    }
    Err("too many syntax errors".to_string())
}

/// 把出错处的 `a?.b!.c` 改成 `a .b!.c`。
///
/// TypeScript 接受 `a?.b!.c = 1` 并能编译，解析器不接受。这里只取名称，去掉可选链不影响结果。
fn plain_member_access(text: &str, start: usize, end: usize) -> Option<String> {
    let target = text.get(start..end)?;
    if !target.contains("?.") || !target.contains('!') {
        return None;
    }
    let plain = target.replace("?.", " .");
    Some([text.get(..start)?, &plain, text.get(end..)?].concat())
}

fn read_program(kind: ScriptKind, program: &Program<'_>) -> ScriptFacts {
    let mut facts = ScriptFacts::default();
    for statement in &program.body {
        read_module_statement(statement, &mut facts);
    }
    if kind == ScriptKind::Frontend {
        read_bindings(program, &mut facts);
    }
    facts
}

fn read_module_statement(statement: &Statement<'_>, facts: &mut ScriptFacts) {
    match statement {
        Statement::ImportDeclaration(import) if import.import_kind != ImportOrExportKind::Type => {
            facts.imports.push(import.source.value.to_string());
        }
        Statement::ExportAllDeclaration(export)
            if export.export_kind != ImportOrExportKind::Type =>
        {
            facts.imports.push(export.source.value.to_string());
            match &export.exported {
                Some(name) => {
                    facts.exports.insert(name.name().to_string());
                }
                None => facts.open_exports = true,
            }
        }
        Statement::ExportFromDeclaration(export)
            if export.export_kind != ImportOrExportKind::Type =>
        {
            facts.imports.push(export.source.value.to_string());
            for specifier in &export.specifiers {
                facts.exports.insert(specifier.exported.name().to_string());
            }
        }
        Statement::ExportNamedDeclaration(export)
            if export.export_kind != ImportOrExportKind::Type =>
        {
            for specifier in &export.specifiers {
                facts.exports.insert(specifier.exported.name().to_string());
            }
        }
        Statement::ExportDeclaration(export) => match &export.declaration {
            Declaration::VariableDeclaration(variables) => {
                for (name, _) in named_variables(variables) {
                    facts.exports.insert(name);
                }
            }
            Declaration::FunctionDeclaration(function) => {
                note_dataflow_hook(function, facts);
                if let Some(id) = &function.id {
                    facts.exports.insert(id.name.to_string());
                }
            }
            Declaration::ClassDeclaration(class) => {
                if let Some(id) = &class.id {
                    facts.exports.insert(id.name.to_string());
                }
            }
            _ => {}
        },
        Statement::ExportDefaultDeclaration(export)
            if !matches!(
                export.declaration,
                ExportDefaultDeclarationKind::TSInterfaceDeclaration(_)
            ) =>
        {
            facts.exports.insert("default".to_string());
        }
        Statement::FunctionDeclaration(function) => note_dataflow_hook(function, facts),
        Statement::TSExportAssignment(_) => facts.open_exports = true,
        Statement::ExpressionStatement(statement) => {
            let Expression::AssignmentExpression(assignment) = &statement.expression else {
                return;
            };
            let Some(member) = assignment.left.as_member_expression() else {
                return;
            };
            if member.is_specific_member_access("module", "exports") {
                facts.open_exports = true;
            } else if member.object().is_specific_id("exports") {
                match member.static_property_name() {
                    Some(name) => {
                        facts.exports.insert(name.to_string());
                    }
                    None => facts.open_exports = true,
                }
            }
        }
        _ => {}
    }
}

fn note_dataflow_hook(function: &Function<'_>, facts: &mut ScriptFacts) {
    if let Some(id) = &function.id
        && DATAFLOW_HOOKS.contains(&id.name.as_str())
    {
        facts.dataflow_hooks.insert(id.name.to_string());
    }
}

fn named_variables<'b, 'a>(
    variables: &'b VariableDeclaration<'a>,
) -> impl Iterator<Item = (String, Option<&'b Expression<'a>>)> {
    variables.declarations.iter().filter_map(|variable| {
        let name = variable.id.get_identifier_name()?;
        Some((name.to_string(), variable.init.as_ref()))
    })
}

fn read_bindings(program: &Program<'_>, facts: &mut ScriptFacts) {
    let constants = Constants::collect(program);
    if facts.exports.contains("CustomActions") {
        let actions = constants.named("CustomActions", 0);
        facts.fallback = Some(PageBinding {
            open: actions.open,
            functions: actions.entries.into_keys().collect(),
        });
    }
    if !constants.objects.contains_key("CustomJS") {
        // 导出了却没有这个常量：由别的文件转发，或写法没见过，不能当作「没有绑定」
        facts.open_bindings = facts.open_exports || facts.exports.contains("CustomJS");
        return;
    }
    let map = constants.named("CustomJS", 0);
    facts.open_bindings = map.open;
    for (key, value) in map.entries {
        let hooks = constants.members(value, 0);
        let actions = match hooks.entries.get("CustomActions") {
            Some(actions) => constants.members(actions, 0),
            None => Members::default(),
        };
        facts.bindings.insert(
            key,
            PageBinding {
                open: hooks.open || actions.open,
                functions: actions.entries.into_keys().collect(),
            },
        );
    }
}

/// 一个对象在模块加载完成后的成员；同名成员以后写的为准。
#[derive(Default)]
struct Members<'b, 'a> {
    entries: BTreeMap<String, &'b Expression<'a>>,
    open: bool,
}

impl Members<'_, '_> {
    fn unknown() -> Self {
        Self {
            entries: BTreeMap::new(),
            open: true,
        }
    }

    fn extend(&mut self, other: Self) {
        self.entries.extend(other.entries);
        self.open |= other.open;
    }
}

/// 对一个顶层常量的追加写入。
enum Addition<'b, 'a> {
    /// `Object.assign(常量, 对象)`
    Merge(&'b Expression<'a>),
    /// `常量.键 = 值`
    Set(String, &'b Expression<'a>),
    /// 键算不出来的写入
    Unknown,
}

/// 文件顶层的常量，以及模块加载时对它们的追加写入。
///
/// `Object.assign(共用, {...})` 改的是共用对象本身，所有引用它的页面都会多出这些函数，
/// 所以追加记在常量名下，而不是只算进写着它的那一处。
struct Constants<'b, 'a> {
    objects: HashMap<String, Option<&'b Expression<'a>>>,
    additions: HashMap<String, Vec<Addition<'b, 'a>>>,
}

/// 常量互相引用的深度上限；超过时当作列不出来。
const MAX_DEPTH: usize = 16;

impl<'b, 'a> Constants<'b, 'a> {
    fn collect(program: &'b Program<'a>) -> Self {
        let mut constants = Self {
            objects: HashMap::new(),
            additions: HashMap::new(),
        };
        for statement in &program.body {
            let variables = match statement {
                Statement::VariableDeclaration(variables) => variables,
                Statement::ExportDeclaration(export) => match &export.declaration {
                    Declaration::VariableDeclaration(variables) => variables,
                    _ => continue,
                },
                Statement::ExpressionStatement(statement) => {
                    constants.note_statement(&statement.expression);
                    continue;
                }
                _ => continue,
            };
            for (name, value) in named_variables(variables) {
                if let Some(value) = value {
                    constants.note_merges(value, 0);
                }
                constants.objects.insert(name, value);
            }
        }
        constants
    }

    /// 顶层语句：`常量.键 = 值`、`常量 = 值` 或单独一句 `Object.assign(...)`。
    fn note_statement(&mut self, expression: &'b Expression<'a>) {
        let Expression::AssignmentExpression(assignment) = expression.get_inner_expression() else {
            self.note_merges(expression, 0);
            return;
        };
        self.note_merges(&assignment.right, 0);
        if let AssignmentTarget::AssignmentTargetIdentifier(target) = &assignment.left {
            let addition = Addition::Merge(&assignment.right);
            self.add(target.name.as_str(), addition);
        } else if let Some(member) = assignment.left.as_member_expression() {
            self.note_member(member, &assignment.right);
        }
    }

    fn note_member(&mut self, member: &'b MemberExpression<'a>, value: &'b Expression<'a>) {
        match member.object().get_inner_expression() {
            Expression::Identifier(object) => {
                let addition = match member.static_property_name() {
                    Some(name) => Addition::Set(name.to_string(), value),
                    None => Addition::Unknown,
                };
                self.add(object.name.as_str(), addition);
            }
            // `CustomJS["x"].CustomActions = ...` 这类更深的写入：只知道根对象变了
            object => {
                let mut root = object;
                while let Some(member) = root.as_member_expression() {
                    root = member.object().get_inner_expression();
                }
                if let Expression::Identifier(root) = root {
                    self.add(root.name.as_str(), Addition::Unknown);
                }
            }
        }
    }

    fn add(&mut self, name: &str, addition: Addition<'b, 'a>) {
        self.additions
            .entry(name.to_string())
            .or_default()
            .push(addition);
    }

    /// 找出对象字面量各层里的 `Object.assign(常量, ...)`。
    fn note_merges(&mut self, expression: &'b Expression<'a>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        match expression.get_inner_expression() {
            Expression::ObjectExpression(object) => {
                for property in &object.properties {
                    match property {
                        ObjectPropertyKind::ObjectProperty(property) => {
                            self.note_merges(&property.value, depth + 1);
                        }
                        ObjectPropertyKind::SpreadProperty(spread) => {
                            self.note_merges(&spread.argument, depth + 1);
                        }
                    }
                }
            }
            Expression::CallExpression(call) if is_object_assign(call) => {
                let mut arguments = call.arguments.iter();
                let target = arguments.next().and_then(Argument::as_expression);
                let target = target.map(Expression::get_inner_expression);
                for argument in arguments {
                    let source = argument.as_expression();
                    if let Some(source) = source {
                        self.note_merges(source, depth + 1);
                    }
                    if let Some(Expression::Identifier(target)) = target {
                        let addition = source.map_or(Addition::Unknown, Addition::Merge);
                        self.add(target.name.as_str(), addition);
                    }
                }
            }
            _ => {}
        }
    }

    fn named(&self, name: &str, depth: usize) -> Members<'b, 'a> {
        let Some(Some(value)) = self.objects.get(name) else {
            return Members::unknown();
        };
        let mut members = self.members(value, depth + 1);
        for addition in self.additions.get(name).into_iter().flatten() {
            match addition {
                Addition::Merge(source) => members.extend(self.members(source, depth + 1)),
                Addition::Set(key, value) => {
                    members.entries.insert(key.clone(), value);
                }
                Addition::Unknown => members.open = true,
            }
        }
        members
    }

    fn members(&self, expression: &'b Expression<'a>, depth: usize) -> Members<'b, 'a> {
        if depth > MAX_DEPTH {
            return Members::unknown();
        }
        match expression.get_inner_expression() {
            Expression::ObjectExpression(object) => {
                let mut members = Members::default();
                for property in &object.properties {
                    match property {
                        ObjectPropertyKind::ObjectProperty(property) => {
                            match property.key.static_name() {
                                Some(name) => {
                                    members.entries.insert(name.to_string(), &property.value);
                                }
                                None => members.open = true,
                            }
                        }
                        ObjectPropertyKind::SpreadProperty(spread) => {
                            members.extend(self.members(&spread.argument, depth + 1));
                        }
                    }
                }
                members
            }
            Expression::Identifier(name) => self.named(name.name.as_str(), depth),
            Expression::CallExpression(call) if is_object_assign(call) => {
                let mut members = Members::default();
                for argument in &call.arguments {
                    match argument.as_expression() {
                        Some(source) => members.extend(self.members(source, depth + 1)),
                        None => members.open = true,
                    }
                }
                members
            }
            _ => Members::unknown(),
        }
    }
}

fn is_object_assign(call: &CallExpression<'_>) -> bool {
    call.callee.is_specific_member_access("Object", "assign")
}
