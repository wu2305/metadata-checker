//! 门户（`.tpg` / `.mpg`）：资源树列出了哪些页面。
//!
//! 页面是否发布、面向哪种终端，都由门户决定：被某个门户列出即为发布，PC 还是移动取决于
//! 列出它的门户类型。只从另一张页面点得到的页面不在此列。

#[cfg(test)]
use super::TableIdentity;
use super::project::items;
use super::{
    LinkVia, MenuEntry, PageKind, UiDocument, UiKind, UiLink, UiProject, Visibility, text,
};
use serde_json::Value;

/// 沿资源树向下时累积的菜单状态。
#[derive(Clone, Default)]
struct Trail {
    menu_path: Vec<String>,
    visibility: Visibility,
}

impl Trail {
    /// 进入一个菜单节点：标题接在后面，可见性与上级叠加。
    fn enter(&self, caption: Option<&str>, settings: &Value) -> Self {
        let mut trail = self.clone();
        trail.menu_path.extend(caption.map(str::to_string));
        trail.restrict(settings);
        trail
    }

    /// 叠加一层 `visible` / `visibleCondition`；上级已隐藏时下级条件不起作用。
    fn restrict(&mut self, settings: &Value) {
        match settings.get("visible") {
            Some(Value::Bool(false)) => self.visibility = Visibility::Hidden,
            Some(Value::String(visible)) if visible == "false" => {
                self.visibility = Visibility::Hidden;
            }
            Some(Value::String(visible)) if visible == "condition" => {
                let Some(condition) = text(settings, "visibleCondition") else {
                    return;
                };
                match &mut self.visibility {
                    Visibility::Hidden => {}
                    Visibility::Conditional(conditions) => conditions.push(condition.to_string()),
                    Visibility::Visible => {
                        self.visibility = Visibility::Conditional(vec![condition.to_string()]);
                    }
                }
            }
            _ => {}
        }
    }
}

pub(super) fn parse(
    project: &UiProject<'_>,
    path: &str,
    kind: UiKind,
    content: &Value,
) -> UiDocument {
    let mut document = UiDocument::new(path, kind);
    if let Some(root) = content.get("resourceRoot") {
        // 根节点只是容器，标题不出现在菜单里
        let trail = Trail::default().enter(None, root);
        visit(project, root, "resourceRoot", &trail, &mut document);
    }
    document
}

fn visit(
    project: &UiProject<'_>,
    node: &Value,
    json_path: &str,
    trail: &Trail,
    document: &mut UiDocument,
) {
    if let Some(reference) = text(node, "resPath") {
        mount(project, node, reference, json_path, trail, document);
    }
    for (index, child) in items(node, "children").enumerate() {
        let caption = text(child, "caption").or_else(|| text(child, "id"));
        let child_path = format!("{json_path}.children[{index}]");
        visit(
            project,
            child,
            &child_path,
            &trail.enter(caption, child),
            document,
        );
    }
}

/// 挂载一个资源。文件夹展示其中全部页面，个别子项可在 `childrenProperties` 里单独隐藏。
fn mount(
    project: &UiProject<'_>,
    node: &Value,
    reference: &str,
    json_path: &str,
    trail: &Trail,
    document: &mut UiDocument,
) {
    let target = match project.resolve_path(&document.path, reference) {
        Ok(target) => target,
        Err(problem) => return document.report(json_path, problem.to_string()),
    };
    let pages: Vec<(PageKind, String)> = project
        .files_under(&target)
        .filter_map(|file| Some((PageKind::from_path(file)?, file.to_string())))
        // 文件夹里放着门户自己时不算它列出了自己
        .filter(|(_, file)| *file != document.path)
        .collect();
    if pages.is_empty() {
        match project.page_at(target) {
            Ok((kind, target)) => document.links.push(UiLink {
                json_path: json_path.to_string(),
                kind,
                target,
                via: LinkVia::Menu(MenuEntry {
                    menu_path: trail.menu_path.clone(),
                    visibility: trail.visibility.clone(),
                    via_folder: None,
                }),
            }),
            Err(problem) => document.report(json_path, problem.to_string()),
        }
        return;
    }
    for (kind, page) in pages {
        let relative = page.strip_prefix(&format!("{target}/")).unwrap_or(&page);
        let entry = folder_entry(node, relative, trail);
        document.links.push(UiLink {
            json_path: json_path.to_string(),
            kind,
            target: page.clone(),
            via: LinkVia::Menu(MenuEntry {
                menu_path: entry.menu_path,
                visibility: entry.visibility,
                via_folder: Some(target.clone()),
            }),
        });
    }
}

/// 文件夹中一个页面的菜单状态。`childrenProperties` 以相对路径为键，对子文件夹的设置
/// 同样作用于其中的页面。
fn folder_entry(node: &Value, relative: &str, trail: &Trail) -> Trail {
    let mut entry = trail.clone();
    let mut start = 0;
    while start < relative.len() {
        let end = relative[start..]
            .find('/')
            .map_or(relative.len(), |length| start + length);
        let settings = node
            .get("childrenProperties")
            .and_then(|properties| properties.get(&relative[..end]))
            .unwrap_or(&Value::Null);
        let name = &relative[start..end];
        entry = entry.enter(Some(text(settings, "caption").unwrap_or(name)), settings);
        start = end + 1;
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entries(content: Value) -> (Vec<(String, MenuEntry)>, Vec<super::super::Unresolved>) {
        let files = [
            "ana/收入.dash",
            "ana/日报/a.rpt",
            "ana/日报/旧/b.rpt",
            "app/门户.app/index.mpg",
            "app/门户.app/home.spg",
        ];
        let project = UiProject::new(
            files.map(String::from),
            Some("DEV".to_string()),
            TableIdentity::File,
            |path| anyhow::bail!("portals do not read {path}"),
        );
        let document = parse(
            &project,
            "app/门户.app/index.mpg",
            UiKind::MobilePortal,
            &content,
        );
        let links = document
            .links
            .into_iter()
            .map(|link| match link.via {
                LinkVia::Menu(entry) => (link.target, entry),
                other => panic!("portal produced {other:?}"),
            })
            .collect();
        (links, document.unresolved)
    }

    /// 上级菜单的隐藏与条件都作用到页面上。
    #[test]
    fn visibility_is_inherited_from_parent_menus() {
        let (links, unresolved) = entries(json!({"resourceRoot": {"id": "root", "children": [
            {"caption": "经营", "visible": "condition", "visibleCondition": "USER_INGROUP('a')", "children": [
                {"caption": "收入", "resPath": "/DEV/ana/收入.dash", "visible": true},
                {"caption": "首页", "resPath": "home.spg", "visible": "condition", "visibleCondition": "1=1"},
            ]},
            {"caption": "停用", "visible": "false", "children": [
                {"caption": "收入", "resPath": "$ANA:/收入.dash", "visible": "condition", "visibleCondition": "1=1"},
            ]},
        ]}}));
        assert!(unresolved.is_empty(), "{unresolved:?}");
        let conditions = |texts: &[&str]| {
            Visibility::Conditional(texts.iter().map(ToString::to_string).collect())
        };
        let summary: Vec<_> = links
            .iter()
            .map(|(target, entry)| {
                (
                    target.as_str(),
                    entry.menu_path.join("/"),
                    entry.visibility.clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "ana/收入.dash",
                    "经营/收入".to_string(),
                    conditions(&["USER_INGROUP('a')"])
                ),
                (
                    "app/门户.app/home.spg",
                    "经营/首页".to_string(),
                    conditions(&["USER_INGROUP('a')", "1=1"])
                ),
                ("ana/收入.dash", "停用/收入".to_string(), Visibility::Hidden),
            ]
        );
    }

    /// 挂载文件夹时展开其中的页面，子文件夹被隐藏则其中页面一并隐藏。
    #[test]
    fn folders_expand_to_their_pages() {
        let (links, _) = entries(json!({"resourceRoot": {"children": [
            {"caption": "日报", "type": "fold", "resPath": "$ANA:/日报", "childrenProperties": {
                "a.rpt": {"caption": "酒店日报"},
                "旧": {"visible": "false"},
            }},
        ]}}));
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].0, "ana/日报/a.rpt");
        assert_eq!(links[0].1.menu_path, ["日报", "酒店日报"]);
        assert_eq!(links[0].1.visibility, Visibility::Visible);
        assert_eq!(links[0].1.via_folder.as_deref(), Some("ana/日报"));
        assert_eq!(links[1].0, "ana/日报/旧/b.rpt");
        assert_eq!(links[1].1.visibility, Visibility::Hidden);
    }

    /// 找不到的资源要报出来，不产生链接。
    #[test]
    fn missing_resources_are_reported() {
        let (links, unresolved) = entries(json!({"resourceRoot": {"children": [
            {"caption": "没了", "resPath": "/DEV/ana/没了.dash"},
            {"caption": "静态页", "resPath": "help.html"},
        ]}}));
        assert!(links.is_empty());
        assert_eq!(unresolved.len(), 2);
        assert_eq!(unresolved[0].json_path, "resourceRoot.children[0]");
    }
}
