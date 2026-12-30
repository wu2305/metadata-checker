# Graph schema (contract version 1)

Generated from `src/graph_schema.rs` by `metadata-checker --graph-schema --human`. Do not edit by hand.

## Elements

- Project nodes have label `Node` with properties `id`, `node_type`, `path`, `name`, `meta`, `origin_file`.
- Edges are typed by edge-type name and carry `field_path`, `meta`, `origin_file`.
- The graph also holds `IndexState` records (not project nodes) with properties `key`, `value`; match them as `(s:IndexState)`, never as `(n:Node)`.
  - `file_state:<file path>`: One per scanned file, including a page with no canvas. Its presence is the evidence that the file was scanned; a Page node without it was left by an older scanner version, which created Page nodes for link or embed targets whose files do not exist. Value: JSON: file_path, file_hash, mtime, size, node_ids (the node ids the file produced).
  - `scanner_entry:<file path>`: Scan diagnostics of one file: what the scanner could not use. This is where an unresolved link or embed target, a duplicate component id or a parse failure is recorded. Value: JSON: counts unrecognized_container_key, duplicate_component_id, parse_failed, unresolved_reference, and occurrences, an array with one item per problem: code (SCANNER_UNRESOLVED_REFERENCE, ...), location {source_file, node_id, json_path}, detail (the reason).
  - `origin_file:<file path>`: Source contribution ledger of one file, on an ownership-bound graph (.grafeo opened with a project binding). It completes what the origin_file property of nodes and edges already says: which nodes the file only mentions, because another file owns them. The file's own nodes and edges are not repeated here; read them from the graph. Its presence is what makes a source revocation possible without touching other files' facts; a graph without these records has no provable provenance, so an empty one plus ownership markers is the normal state of a fresh ownership database. Value: JSON: origin_file (equal to the key suffix), revision, graph_nodes and graph_edges (how many nodes and edges carry this origin_file), references (ids of this file's nodes that no file defines), shared (array of {origin_file, kind: Definition|Reference, node}: this file's version of nodes the graph holds from another file, or holds as a placeholder). In a graph from an older version, or for a file whose ledger does not match the graph: origin_file, revision, entities, edges in full.
  - `ownership_schema_version`: Single record: the ownership schema marker of an ownership-bound graph. Present means this database claims to carry source ledgers. A graph with figures but neither this nor the other ownership markers is rejected as having no source ledger; an ownership database opened without the markers is rejected too. These markers are written last, after the ledgers, because there are no transactions here. Value: Plain text holding an integer (currently 2), not JSON.
  - `ownership_ledger_version`: Single record: the payload version of the source ledgers above. Version 1 holds every ledger in full; version 2 leaves out what the graph already says. A missing or newer version was written by another version of the code, so the ledgers cannot be read. Value: Plain text holding an integer (currently 2; 1 is still readable), not JSON.
  - `project_binding_schema_version`: Single record: the version of the project binding record below. It says the binding itself can be interpreted. Value: Plain text holding an integer (currently 1), not JSON.
  - `project_binding`: Single record: which project this graph belongs to. Opening an ownership database with a different binding is rejected rather than silently reading another project's facts. Value: Plain text: the project binding string, not JSON.
- `meta` is JSON text, not a map.

## Node types

### Page

A SuperPage file (.spg), or a page that another page refers to.

- id: page:<project-relative path>
- path: The .spg path. In a project scan every Page node has a scanned file behind it: a link or embed whose target file does not exist produces no Page node (see absent_when of ActionNavigates and EmbedsPage). A graph built by an older scanner version may still hold a dangling Page until its next scan. A missing Contains edge alone does not tell whether the page was scanned, since a scanned page with no canvas has none.
- meta: none
- notes: No meta.

### Ui

A dashboard (.dash), a report (.rpt) or a portal (.tpg, .mpg).

- id: ui:<project-relative path>
- path: The project-relative file path. Every Ui node has a scanned file behind it.
- meta keys:
  - `kind` (string, always present): dashboard | report | portal.
  - `device` (string): Portals only: desktop (.tpg) or mobile (.mpg). A dashboard or report has no device of its own; it takes the device of the portals that list it (see OpensPage).
- notes: Portals list dashboards, reports and pages through OpensPage edges. See the rule portals-list-pages-and-decide-the-device for what a missing one means. Do not read the device from the file name.

### Component

A component inside a page, dashboard or report (including the canvas root, dialogs and the sheets of a report).

- id: comp:<page path>|<component id> | comp:<dashboard path>|<parent id>.<component id> (panels and map layers, whose ids are only unique inside their parent) | comp:<page path>|<component id>@<n> (another component with an id that is already used on that page; see notes)
- path: The page path the component lives in.
- meta keys:
  - `component_type` (string): The component's type string.
  - `json_path` (string): Location of the component inside the page JSON.
  - `parent_id` (string): Id of the enclosing component; absent on the root.
  - `properties` (object): Object with the extracted properties (exp, value, visibleCondition, disableCondition, submitField, ...). On pages also what the user sees and must do: title (the label), name (for example the title of a dialog), notNull ("true": the input must be filled in), disable ("true": always locked; "condition": locked while disableCondition holds), validMessage (shown when validExp fails), defaultPanel, defaultStep, defaultTab. On dashboards and reports: title, name, value, tooltip, url, visible, visibleCondition, and the settings of a filter control (scope, autoFilter, impactSource, optionType, dateType).
  - `options` (array): Pages: the choices written on the component itself (a select, radio or checkbox list), as authored. Choices that come from a data source are Reads and DependsOn edges instead.
  - `dataSet` (string): Bound data set, on data-bound components.
  - `source` (string): Data source reference, on data-bound components.
  - `data_context_component_id` (string): Component that supplies the data context.
  - `data_context_dataSet` (string): Data set of that data context.
  - `data_context_json_path` (string): JSON path of that data context.
  - `data_context_source` (string): Source of that data context.
- notes: A condition property that is switched off in the page (see the rule switched-off-settings-are-left-out) is not in properties and has no Condition node. Copying a panel or list column keeps the ids inside it, so one page can hold several components with the same id. One of them keeps the plain id, the others are <id>@2, <id>@3, ... in page order; parent_id and json_path tell them apart. An expression or action that names the id is linked to the one with the plain id, which is a choice the page itself does not make explicit. Some components (for example the canvas root, or a dialog that is only the target of a showDialog action) have no meta. A filter control's scope lists the component ids it is configured for; no edge is written for it. The controls that a filter expression actually refers to are DependsOn edges.

### Model

A data model: a table file (.tbl, which may hold a dataflow), a source of one page, or a table in a database.

- id: model:<path of the .tbl file> (for example model:data/tables/sales/orders.tbl; name holds the file name, orders) | model:<page path>|<source id> (a source of one page) | model:db:<datasource>/<schema>.<table> (a table in a database; the schema is left out when the file names none) | model:<name> (only in a redb graph scanned without a project binding, see notes)
- path: The .tbl file for a table file, the page for a source of a page, and 'database' for a table in a database. In a redb graph scanned without a project binding it can also be a path as written by a referring file, or a placeholder.
- meta keys:
  - `modelType` (string): Model kind: App or DataFlow (a scanned .tbl), DatabaseTable (a table in a database), dwtable (a page source bound to a table file), workflow (a page source that lists workflow tasks). PhysicalTable and DataFlowDependency mark a table that was only referred to because its own file could not be read, or was not scanned.
  - `sourcePath` (string): Table path as the page source writes it.
  - `datasource` (string): DatabaseTable: the data source that holds the table.
  - `dbSchema` (string): DatabaseTable: schema inside the data source.
  - `landed` (bool): Only present, and false, on an un-landed dataflow: a .tbl dataflow with an empty dbTableName, which fetches data on the fly and has no stored table (and no OutputsTo edge).
  - `dimensions` (array): Array of all field definitions, dimensions first and then measures (name, dbfield, dataType, isDimension, length).
  - `embeddedIn` (string): Page name, on a dataflow embedded in a page.
  - `settings` (object): Table file: how the table is loaded, updated and checked, with the file's own names: primaryKeys, extractDataEnabled, extractMethod (Merge, ...), mergeData, mergeIgnoreFields, incrementSortField, periodType, slowChangeMethod, lastUpdateTime and lastUpdateUser (columns filled on every change), sorts, hierarchies, auditRules, ...
  - `aliasMap` (object): Dataflow: alias to table mapping.
  - `internalDeps` (object): Dataflow: dependencies between internal nodes.
  - `nodeFields` (object): Dataflow: fields per internal node.
  - `nodeFilters` (object): Dataflow: filters per internal node.
  - `nodeJoinConditions` (object): Dataflow: join conditions per internal node.
  - `nodeTablePaths` (object): Dataflow: table path per internal node.
  - `nodeTypes` (object): Dataflow: type per internal node.
  - `nodeUnionMaps` (object): Dataflow: union mappings per internal node.
- notes: A table is identified by its file, because several folders can hold a file with the same name and different content. To find a table by name, match n.name (one row per file with that name) and read the path. The table in the database is another node: the file points at it with OutputsTo, and several files can point at the same one; its columns are on the files. A source declared on a .spg page is a page-local model. On dashboards and reports a source bound to a table is not a node of its own: expressions point straight at the table and its columns, and the source id is kept on the UiToTable edge; only a dataflow defined inside the dashboard or report is a page-local model. In a redb graph scanned without a project binding, tables and page sources are model:<name>, so tables with the same file name collapse into one node, and so do page sources with the same id.

### Field

A table field, or a non-table symbol: a page parameter, a user property or a system variable.

- id: field:<path of the .tbl file>|<dbfield> (a column of a table; name holds the display name) | field:<page path>|<source id>.<dbfield> (in the source segment of page field ids, encode % as %25 and . as %2E. Keep the column and path verbatim) | field:<path of the .tbl file>|* and field:<page path>|<source id>.* (stand for all columns; target of loadData-style writes) | field:<model>.<display name> (only in a redb graph scanned without a project binding; see the Model notes) | param:<page path>|<param name> | param:<path of the .tbl file>|<param name> (a parameter a table or dataflow declares) | param:<page path>|<source id>.<param name> (a parameter of a dataflow defined in a page) | param:<page name>/<param name> (legacy link parameter; not emitted by the current scanner) | user:<namespace>.<name> (the part after $; the namespace is usually user, but =$project.name gives user:project.name) | system:<name>
- path: The path of the model the field belongs to (the .tbl path for field:, or the .spg path for a field of a dataflow embedded in a page), the page path for param:, and 'system' for user: and system:.
- meta keys (open: other keys can occur):
  - `kind` (string): param | user_property | system_var on non-table symbols; implicit on the model's totalRowCount__ field.
  - `name` (string): Display name of the column, usually Chinese.
  - `dataType` (string): Field data type.
  - `dbfield` (string): Physical column name.
  - `isDimension` (bool): Whether the field is a dimension; false on a measure.
  - `param_id` (string): On a declared page parameter: the internal id (param1) that expressions on the page use for it. The node is named by the parameter's name, which is what other pages pass.
  - `declared` (bool): On a page parameter: true when the page declares it. False means another page passes this parameter but the page does not declare it, so the page cannot use the value.
  - `defaultValue` (any): On a declared parameter of a page, table or dataflow: the value used when none is passed; may hold an expression.
  - `desc` (any): Description, as written in the file.
  - `length` (number or null): Declared length; null on some dimensions copied from a page-embedded dataflow.
  - `description` (string): Field description.
  - `inputField` (string): Dataflow: upstream input field.
  - `source_input_field` (string): Dataflow: upstream input field (source form).
  - `originalField` (string): Dataflow: original field behind an alias.
  - `originalNode` (string): Dataflow: node the original field belongs to.
  - `exp` (string): Dataflow: computed-field expression.
  - `source_expr` (string): Dataflow: expression text the field came from.
  - `source_expr_models` (array): Names of the models the expression refers to (strings), when it refers to any.
  - `dimensionPath` (string): Dataflow: dimension path.
  - `businessDesc` (string): Business description written on the field definition.
  - `fieldRole` (string): Role of the field as authored.
  - `hidden` (bool): Field is hidden, as authored.
  - `isPrimaryKey` (bool): Field is a primary key, as authored.
  - `defaultValueExp` (string): Default-value expression, as authored.
  - `aggType` (string): Aggregation type, as authored.
  - `isAggFun` (bool): Whether the field is an aggregate, as authored.
  - `periodType` (string): Period type, as authored.
  - `dateFormat` (string): Date format, as authored.
  - `dateKeyValueFormat` (string): Date key/value format, as authored.
  - `displayFormat` (string): Display format, as authored.
  - `displayDimension` (string): Display dimension, as authored.
  - `textField` (string): Text field, as authored.
  - `decimal` (number): Decimal places, as authored.
  - `precision` (number): Precision, as authored.
  - `geoType` (string): Geo type, as authored.
  - `extractable` (bool): Extractable flag, as authored.
  - `isAutoInc` (bool): Auto-increment flag, as authored.
  - `newborn` (bool): Newborn flag, as authored.
  - `isOriginalFieldInvalid` (bool): Whether the original field is invalid, as authored.
  - `fileModifyTimeField` (string): File modify-time field, as authored.
  - `fieldStorageInfo` (object): Storage details of the field, as authored.
  - `modifiedInfo` (object): Modification details of the field, as authored.
  - `labels` (array): Labels on the field, as authored.
- notes: For a table field, meta is a copy of the field's dimension or measure definition in the .tbl, plus the source_* keys the scanner adds, so keys other than the ones listed can occur: the platform adds dimension properties over time. A column has one node, identified by its database name (dbfield), which is what pages, dashboards and reports write; its display name is the node's name. The display name is used in the id only when the file gives no dbfield. A page source bound to a table has its own field nodes for the columns the page uses, each with a FieldAlias edge to the table's column.

### Action

An action configured on a component (click handler and similar).

- id: action:<page path>|<component id>|<action id>
- path: The page path the action lives in.
- meta keys:
  - `triggerType` (string, always present): Event that fires the action, for example click; may be an empty string.
  - `condition` (any or null, always present): Raw condition value as authored, or null (null on every action seen so far).
  - `conditionExp` (string or null, always present): Condition expression, or null. The platform evaluates it only when enabled is "condition".
  - `enabled` (string, always present): "true" (always runs), "condition" (runs when conditionExp holds) or "false" (switched off, never runs).
  - `order` (number, always present): Position in the component's action list, from 1. See the rule actions-run-in-order.
  - `title` (string): Name the author gave the action, often what the step is for. Absent on most actions.
  - `waitStatus` (string): Result of the earlier action this one waits for: success, fail or end (either). Absent means success.
  - `waitPrev` (string or null, always present): Which earlier action this one waits for: 'nowait' or a '<component>.<action>' reference; null means the one before it.
  - `settings` (object): Pages: the action's other settings with the file's own key names, for example dataRange (which rows an updateData / deleteData touches, see the rule row-scope-of-updates), primaryKeyFieldValues, confirmMsg, successMsg, errorMsg, closeWhenSuccess, content (showMessage), compId / propertyName / propertyValue (setComponentProperty), models (refreshModels), url (webAPI, without its query string). Values passed to webAPI and script actions are left out, because they can hold credentials; those of link and setParamValue are on their PassesParam / ActionSetsParam edges.
- notes: A setting that is switched off, such as a confirmMsg without showConfirmDialog, is not in settings. The action's own type (submitData, link, ...) is not stored in meta; it shows in the edges the action has (see each Action* edge type) and in the node name (<actionType>:<action id>). A switched-off action (enabled "false") has only its incoming Triggers edge: what it would write, open or call is left out, because it never happens.

### Condition

An expression with a semantic role: a component's exp / visibleCondition / disableCondition, an action's condition or conditionExp, or a model filter clause. On dashboards and reports every expression is one: data items, report cells, filters, sorts, style rules, ${...} text macros and custom fields.

- id: cond:<page path>|<component id>#<property>#<n> (component expression; n is the occurrence index) | cond:<page path>|<component id>#<action id>#conditionExp (action conditionExp) | cond:<page path>|<component id>#<action id>#condition (action condition) | cond:<page path>|<source id>#filter#<n>#exp (model filter expression) | cond:<page path>|<source id>#filter#<n>#clause (model filter clause) | cond:<report path>|<sheet id>#<cell address>#0 (formula of a report cell, for example main#C5#0) | cond:<dashboard or report path>|<component id>#<property path>#<n> (any other expression on a component, for example kpi1#measure#0, or main#C5.filters#1 on a cell) | cond:<dashboard or report path>|<component id>#<action id>.<property path>#<n> (expression inside an action) | cond:<dashboard or report path>|<source id>#customFields.<column>#0 (custom field defined on a source) | cond:<path of the .tbl file>|<step id>#<filter, join, update.set, update.where or column.<dbfield>>#<n> (expression in a dataflow step; n counts from 0) | cond:<path of the .tbl file>|$table#<column.<dbfield>, default.<dbfield> or dataFilter>#0 (expression of the table itself) | cond:<page path>|<source id>.<step id>#... (the same in a dataflow defined in a page, dashboard or report) | cond:<page path>|<source id>#<customFields.<column> or params.<param>>#0 (custom field, or value passed to a parameter, of a page source) | cond:<dashboard or report path>|$page#<property path>#<n> (expression that belongs to no component)
- path: The page or table file the condition lives in.
- meta keys:
  - `condition_type` (string, always present): What kind of expression this is: FieldExp, VisibleCondition (shown while it holds), DisableCondition (locked while it holds), SourceFilterExp, ... On dashboards and reports also CustomFieldExp, ComponentFilter, HavingFilter, SortExp, StyleCondition, ActionValueExp and TextMacro. In tables and dataflows: StepFilter, JoinCondition, ComputedColumn, AggregateColumn, SplitColumn, PivotColumn, UnpivotColumn (the columns or fixed values it takes, one per new row), UpdateAssignment, UpdateCondition, TableColumnExp, TableFilter and ColumnDefault. On page sources: CustomFieldExp, SourceParam, and AutoFilter / AutoSort (an input component that filters or sorts the source by what the user enters, see the rule model-filters-are-conditions; raw_expr is only the filtered column).
  - `effect_type` (string, always present): What the expression controls (for example Compute, Show, Disable, Filter, Join, Write, Default, Sort, Style, Display).
  - `subject_type` (string, always present): Type of the owner.
  - `raw_expr` (string, always present): The expression as written.
  - `normalized_expr` (string, always present): The expression after symbol normalisation. On dashboards and reports: source ids replaced by table names and column names by field names. In tables and dataflows: names replaced by [table].[column] when they stand for one table column.
  - `json_path` (string, always present): Location inside the page or table JSON.
  - `owner_type` (string, always present): Type of the owner.
  - `owner_id` (string, always present): Id of the owner within the page or table.
  - `combined_with` (string): Filter of a page source: OR when a row needs to match only one of the source's filter conditions. Absent means a row must match all of them. Dashboards, reports and dataflows write such a filter as one expression joined with OR.
  - `step` (string): Dataflow: alias of the step the expression is in.
  - `column` (string): Tables and dataflows: display name of the column the expression computes or fills.
  - `join_type` (string): JoinCondition: LeftJoin, InnerJoin, AntiJoin (rows of the left input without a match), SemiJoin, FullJoin.
  - `left` (string): JoinCondition: alias of the left input.
  - `right` (string): JoinCondition: alias of the right input.
  - `split` (object): SplitColumn: how the source column is cut into parts.
  - `referenced_symbols` (array, always present): Array of symbols (model:..., component:..., param:..., option:<column of the option list's table>, user:<property>, system:<name>) the expression references. On dashboards and reports also cell:<address or range> and item:<data item id>.
  - `property` (string): Dashboards and reports: the property path that holds the expression (measure, title.value, C5.filters, ...).
  - `item_id` (string): Id of the data item (compField1, ...) the expression is on.
  - `role` (string): Role of the data item as authored: dimension, measure or dimensionOrMeasure.
  - `caption` (string): Caption of the data item or custom field; may hold ${...} macros.
  - `aggregation` (string): Aggregation set next to the expression; absent when the expression aggregates itself or the field's default applies.
  - `unit` (string): Unit shown after the value.
  - `display_format` (string): Number or date format: the format string when the page defines it, otherwise the platform's format name.
  - `cell` (string): Address of the report cell the expression is on.
  - `row_label` (string): Nearest static text to the left of the cell.
  - `column_label` (string): Static header texts above the cell, top to bottom, joined with ' / '.
- notes: Model filter clauses are Condition nodes owned by the model (json_path starts with sources[...].filter); read raw_expr for the filter fields. On dashboards and reports they are owned by the page, because the table is shared; owner_id is the source id, and the filter applies to every expression that uses that source. Whether an expression is a business metric is not recorded: that differs per customer. Cell addresses and occurrence numbers change when cells or items are inserted, so ids are stable within one graph, not across edits.

### Script

A script file: a backend Nashorn script (<name>.action.ts) or a project's frontend custom.ts. The <name>.action file next to a backend script is its compiled copy and has no node.

- id: script:<project-relative path of the script source file>
- path: The script source file path (<name>.action.ts or custom.ts), the same project-relative path the id carries. Scripts are listed from files that were scanned, so a Script node is backed by a file (unlike a Page node created from a link target).
- meta keys:
  - `kind` (string, always present): backend (<name>.action.ts, Nashorn) or frontend (custom.ts).
  - `content_hash` (string, always present): Hash of the script text (xxh64, hex). A later analysis pins itself to this value; it changes whenever the script text changes.
  - `entry_names` (array): Sorted names that can be called from outside. Backend: the exported names, and the functions a dataflow calls by name (onProcessData, ...). Frontend: every function in a CustomActions map, inside CustomJS or exported directly. Names only, no code.
  - `bindings` (object): Frontend only: the file's CustomJS map as { key: [names in its CustomActions] }, keys as written. A key is an absolute path, a bare file name (every page with that name), a file extension such as spg, or *. An empty list means the entry only has other hooks. Whether a binding takes effect also depends on where the file is; follow ExecutesScript for that.
  - `imports` (array): Backend only: every import specifier as written, in source order. svr-api/... is a platform module; the others are project scripts (see LinksScript).
  - `parse_error` (string): Set when the script has a syntax error; entry_names, bindings and imports are then unknown and absent.
- notes: Written only for a graph bound to a project (--project-ref). The scan lists scripts and who calls them, but does not read what a script does; a script with no further edges is not known to be free of side effects.

### Step

One step of a dataflow: it reads a table, or joins, filters, computes, groups, stacks or updates what its inputs deliver.

- id: step:<path of the .tbl file>|<step id> | step:<page path>|<source id>.<step id> (a dataflow defined in a page, dashboard or report)
- path: The file that defines the dataflow.
- meta keys:
  - `step_type` (string, always present): ModelTable (reads a table file), DbTable (reads a database table), Sql, FileInput, Script, Select (computes and cleans columns), Join, Union, Agg (groups), Distinct (keeps one row per key), RowToCol (turns kinds of rows into columns), ColToRow (turns columns into rows), Update, Output (the result).
  - `order` (number, always present): Position in the dataflow, from 1; every input comes before the step that uses it.
  - `comment` (string): Comment the author wrote on the step.
  - `joins` (array): Join: array of {type, left, right}, in order; left and right are step names. The conditions are the JoinCondition nodes.
  - `union_type` (any): Union: how the branches are combined, as written.
  - `group_by` (array): Agg and RowToCol: names of the grouping columns.
  - `distinct_by` (array): Distinct: columns that must differ between rows.
  - `keep_first_by` (array): Distinct: sort order (column and asc or desc) that decides which of the duplicate rows stays: the first one.
  - `sql` (string): Sql: the statement.
  - `datasource` (string): Sql: data source the statement runs on.
  - `file_name` (string): FileInput: name of the file.
  - `script_name` (string): Script: name of the script; see LinksScript on the model.
  - `changes` (array): Changes to columns that are not formulas, in the file's own form: Refactor (rename, type), Trim, DeleteSpechars, SubString, RemoveField, ...
  - `unused` (bool): Only present, and true, on a step the Output does not use; it has no effect on the result.
- notes: The node's name is the step's alias, which expressions use as [alias].[column]. To read a dataflow: MATCH (m)-[:Contains]->(s) for the steps, sort by order in meta, and follow (c)-[:DependsOn]->(s) back to the filters, joins and formulas (Condition nodes) of a step. The filter of a step applies to its output. For one column, start from DerivesFrom instead. The columns inside a dataflow are not nodes, only its output columns are. Written only for a graph bound to a project (--project-ref).

## Edge types

### UiToTable

A dashboard or report has a data source: a table, or a dataflow defined inside the page.

- endpoints: Ui -> Model
- field_path: always set (The table path as written in the source; the source id for a dataflow defined inside the page.)
- meta keys:
  - `source_id` (string, always present): Source id (model1, ...) that the page's raw expressions use.
  - `table_path` (string): Project-relative path of the table; absent for a dataflow defined inside the page. Tables with the same file name share one Model node, and this path tells which of them the page uses.
- produced by:
  - `scanner/ui.rs::process_ui_document`: One edge per entry of sources whose table file was scanned, or that carries its own dataflow.
- when absent: A source whose table file does not exist or cannot be read has no edge; the gap is a SCANNER_UNRESOLVED_REFERENCE occurrence in the IndexState record scanner_entry:<path>. The edge says that the source is declared, not that anything uses it: see Reads.

### Contains

Structural containment: page contains component, component contains component, model contains field, dataflow contains step.

- endpoints: Page -> Component; Ui -> Component; Component -> Component; Model -> Field; Model -> Step
- field_path: never set (Not set.)
- meta: none
- produced by:
  - `scanner/flow.rs::write_flow_logic`: A table file, or a dataflow defined in a page, dashboard or report: model -> each parameter it declares, and each step of its dataflow.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: Second pass over the page's components: page -> every component, and parent component -> nested component (one Component parent each).
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A dataflow embedded in the page: model -> each of its dimension fields; a model with a filter also contains the implicit field totalRowCount__ (the totalRowCount__ edge is missing when the model node does not exist yet at that point, see DependsOn).
  - `scanner/spg.rs::ensure_model_field`: Every model.field a page expression touches: page source -> field, and table -> column when the table has that column.
  - `scanner/tbl.rs::process_tbl_file_from_string`: A .tbl: model -> each dimension and measure field.
  - `scanner/ui.rs::process_ui_document`: Dashboard or report -> every component (report sheets included), and parent component -> nested component; a dataflow defined inside the page -> each of its fields.
- when absent: Complete for what the scanner parsed.

### Triggers

A component owns an action (the action fires from that component).

- endpoints: Component -> Action
- field_path: never set (Not set.)
- meta: none
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: Actions pass: every action of every component gets component -> action.
  - `scanner/ui.rs::process_ui_document`: The same for actions on dashboards and reports.
- when absent: Complete for what the scanner parsed.

### Reads

A component's expression reads a model field.

- endpoints: Component -> Field; Component -> Model
- field_path: always set (<model>.<field> that is read; just <model> when the expression names the model without a field (a bare ${model1}), which goes with a Model target.)
- meta keys:
  - `actor_kind` (string): component.
  - `actor_id` (string): Component id.
  - `operation` (string): Reads.
  - `reason` (string): Why the edge exists.
  - `json_path` (string): Where in the page JSON the expression is.
  - `source_expr` (string): The expression text.
  - `source_field` (string): The property holding the expression (exp, value, ...).
  - `target_model` (string): Model read.
  - `target_field` (string): Field read.
  - `bare_symbol` (string): Set when the reference had no model prefix and was resolved through the data context.
  - `resolution` (string): How a bare symbol was resolved.
  - `target_model_path` (string): Path of the resolved model.
  - `data_context_component_id` (string): Data-context component used for resolution.
  - `data_context_dataSet` (string): Data set used for resolution.
  - `data_context_json_path` (string): JSON path used for resolution.
  - `data_context_source` (string or null): Source used for resolution.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A component expression (exp, value, visibleCondition, ...) that references model.field, through add_model_read_with_scope.
  - `scanner/spg.rs::add_model_read_with_scope`: Writes the Component -> Model edge and, when the field name is known, the Component -> Field edge; a local model whose source maps to a physical table gets the same pair again on the physical table.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A bare symbol in a component's value that is not a model, component or parameter, inside an inherited data context: resolved against the context's data set.
  - `scanner/ui.rs::process_ui_document`: Dashboards and reports: one edge per component and field, over all expressions of the component (filters, sorts and text included), and through custom fields to the fields they use. The expressions themselves are the Condition nodes that depend on the same field.
  - `scanner/spg/references.rs::link_references`: Every other place in a component that names a declared page source: a property whose whole value is <source>.<field> (a list column's field, a combobox's dimension), ${...} inside text, an = expression, and a property whose value is a source id (dataSet). A name with no source in front is a field of the surrounding data set. The meta holds only source_expr, source_field, json_path and target_model.
- when absent: A component whose expressions reference no model or field has no Reads edge. A component bound through a data context may only show a Reads edge with a bare_symbol resolution. On dashboards and reports the fields used by a source filter are not on the components: they are on the filter's Condition node.

### Writes

A component writes a model field: the one its submitField names, or one of the columns an upload, signature or rich-text component stores its result in.

- endpoints: Component -> Model
- field_path: always set (<model>.<field> that is written.)
- meta keys:
  - `actor_kind` (string): component.
  - `actor_id` (string): Id of the component within its page.
  - `operation` (string): The edge type name.
  - `reason` (string): Human-readable sentence describing why the edge exists.
  - `source_expr` (string): Expression text the edge was derived from.
  - `target_model` (string): Model the edge refers to.
  - `target_field` (string): Field the edge refers to.
  - `source_field` (string): The property that names the column, on the columns of upload, signature and rich-text components.
  - `json_path` (string): Where in the page JSON that property is.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A submitField names a column of the nearest dataSet or a qualified model.field. The model id is case sensitive. BI looks up a visible field short id before splitting the first dot. Use brackets for a literal dotted column, as in model.[a.b]. A disabled or unresolved binding produces no write. A valid binding also adds a FieldWrite edge.
  - `scanner/spg/references.rs::link_references`: The columns of its dataSet that an upload component writes (fileId, fileName, fileSize, modifyTime, fileContent and each moreFields[].name), a richtextinput with attachUploadEnable (the same properties, for its attachments) or a signinput (contentField, modifyTimeField): one edge per property. source_field says which property names the column.
- when absent: Only components with a submitField, and upload, richtextinput and signinput components with a dataSet, produce it.

### FieldWrite

Field-level edge written next to a model-level one by the same actor: a component's submitField or one of its upload columns (see Writes), or an action. Despite the name it is not always a write: meta.operation says which (Writes, ActionWrites, ActionValidates, ActionLoadsData).

- endpoints: Action -> Field; Component -> Field
- field_path: always set (<model>.<field> that is written, validated or loaded; <model>.* for ActionLoadsData.)
- meta keys:
  - `draft_input_order` (array): On a submitData field with multiple contributors, instance ids in order of last possible draft assignment. Selected roots run in selector order, children before parents. For ordinary inputs assigning one row and column, the last active value wins. Actual rows and dynamic conditions depend on runtime state.
  - `input_ids` (array): For project form operations, page-local component instance ids that contribute this field or model, in page order. Resolve each as comp:<page>|<id> to inspect its json_path. Overlapping selections include each instance once.
  - `actor_kind` (string): component | action.
  - `actor_id` (string): Id of the actor.
  - `operation` (string): Writes (component), ActionWrites, ActionValidates or ActionLoadsData: the model-level edge type written next to this one. Filter on it before calling the edge a write.
  - `reason` (string): Why the edge exists.
  - `trigger` (string): Action trigger, on action actors.
  - `source_expr` (string): Value expression, when the write has one.
  - `target_model` (string): Model written.
  - `target_field` (string): Field written; absent on ActionLoadsData.
  - `source_field` (string): The property holding the reference.
  - `json_path` (string): Where in the page JSON the reference is.
- produced by:
  - `scanner/spg.rs::add_model_write_with_scope`: Called for every model-level Writes / ActionWrites / ActionValidates / ActionLoadsData edge; when the field name is non-empty it adds Actor -> Field with the same meta, on the local model and again on the physical table.
- when absent: A write whose field cannot be resolved has only the model-level edge.

### ActionWrites

An action writes to a model (submitData, insertData, updateData, deleteData, ...).

- endpoints: Action -> Model
- field_path: always set (<model>.<field> that is written.)
- meta keys:
  - `draft_input_order` (array): On a submitData field with multiple contributors, instance ids in order of last possible draft assignment. Selected roots run in selector order, children before parents. For ordinary inputs assigning one row and column, the last active value wins. Actual rows and dynamic conditions depend on runtime state.
  - `input_ids` (array): For project form operations, page-local component instance ids that contribute this field or model, in page order. Resolve each as comp:<page>|<id> to inspect its json_path. Overlapping selections include each instance once.
  - `actor_kind` (string): action.
  - `actor_id` (string): Action id.
  - `operation` (string): ActionWrites.
  - `trigger` (string): Event that fires the action.
  - `reason` (string): Why the edge exists.
  - `source_expr` (string): Value expression.
  - `target_model` (string): Model written.
  - `target_field` (string): Field written.
  - `source_field` (string): The property holding the reference.
  - `json_path` (string): Where in the page JSON the reference is.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: submitData links to bound input fields in the selected form. Default scope is the nearest dialog or the page. An explicit dataset submission links to selected models only, because the modified rows are known at runtime. A draft restricted to datasets has no component roots. An unsupported range produces a diagnostic and no write edges.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: updateData and insertData link to their assigned columns. deleteData acts on rows. When checked or highlighted row selection requires a component that cannot be found, the action produces no writes.
  - `scanner/spg/references.rs::link_references`: copyDataTo / importData: one edge per mapped field of the target data set. insertData / updateData / deleteData without field values, and any other target data set: one model-level edge.
- when absent: Action types that write nothing have no such edge.

### ActionReads

An action reads a component, a field, a model or another symbol.

- endpoints: Action -> Field; Action -> Model; Action -> Component
- field_path: always set (<model>.<field> that is read; just <model> when the expression names the model without a field (a bare ${model1}), which goes with a Model target; the component id for a Component target; param:<id>, $user.<property> or $<variable> for the other symbols, as written on the page.)
- meta keys:
  - `actor_kind` (string): action.
  - `actor_id` (string): Action id.
  - `operation` (string): Reads or ActionReads; ActionReads on a Component, parameter, user property or system variable target.
  - `trigger` (string): Event that fires the action.
  - `reason` (string): Why the edge exists.
  - `source_expr` (string): Expression text.
  - `target_model` (string): Model read.
  - `target_field` (string): Field read.
  - `source_field` (string): The property holding the reference.
  - `json_path` (string): Where in the page JSON the reference is.
  - `target_component` (string): Component id, on a Component target.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: An expression-valued field of an insertData / updateData / deleteData action that references model.field.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A link action's data entries: expressions in parameter values.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A setParamValue action's params: expressions in parameter values.
  - `scanner/ui.rs::process_ui_document`: Any expression inside an action on a dashboard or report; and exportData, which reads the component or sheet it exports.
  - `scanner/spg/references.rs::link_references`: Every other place in an action that names a page source, a component, a parameter, a user property or a system variable, for all action types: the target is that field, model, component or symbol. An action that finds its rows by key also reads the key columns (source_field primaryKeyFieldValues). Distinct properties such as dataComponent and submitComponent retain separate read edges even when both target the same component.
- when absent: No action read is emitted for a disabled selector or a missing target.

### ActionNavigates

A link action opens another page.

- endpoints: Action -> Page; Action -> Ui
- field_path: always set (Project-relative path of the target page.)
- meta keys:
  - `actor_kind` (string): action.
  - `actor_id` (string): Action id.
  - `operation` (string): ActionNavigates.
  - `trigger` (string): Event that fires the action.
  - `reason` (string): Why the edge exists.
  - `target_model` (string): Target page name.
  - `reference` (string): Dashboards and reports only: the target as the file writes it, for example $ANA:/sales/detail.rpt. field_path is what it resolves to.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A link action with targetType app whose path is an index into referenceResources that resolves to a .spg page path: the target Page node is upserted, then Action -> Page.
  - `scanner/ui.rs::process_ui_document`: A link action on a dashboard or report whose path resolves to a scanned page, dashboard, report or portal.
- when absent: A link from a .spg page to a dashboard or report produces no edge yet; it is recorded like the cases below. A link whose target cannot be resolved to a page path (index out of range, an absolute path, a URI, an unknown $-prefix, a target that is not .spg) produces no edge and no Page node; the gap is recorded as a SCANNER_UNRESOLVED_REFERENCE occurrence in the IndexState record scanner_entry:<page path> (a link with no path at all is recorded too, as a missing index). A link whose path resolves but whose file is not among the scanned files is treated the same way: no edge, no Page node, no param node under the missing target, and the occurrence's detail names the resolved path. Absence is not proof there is no navigation. The query-time diagnostic UNRESOLVED_PAGE_NAVIGATION only fires for a target node that is missing from the graph, which this scanner never leaves, so it does not cover any of these cases; use the scanner_entry record.

### PassesParam

A value is passed into a parameter: by a link action to the target page, or by a page source to the table or dataflow it reads.

- endpoints: Action -> Field; Component -> Field; Condition -> Field
- field_path: always set (The value expression being passed (for example =model1.fieldA), not a model.field path.)
- meta keys:
  - `actor_kind` (string): action | component (an embedding component).
  - `actor_id` (string): Action id.
  - `operation` (string): PassesParam.
  - `trigger` (string): Event that fires the action.
  - `reason` (string): Why the edge exists.
  - `target_field` (string): Parameter name.
  - `source_expr` (string): Value expression.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A link action with a resolved target page: one Action -> param:<page path>|<param> edge per data entry. The endpoint shares identity with reads and assignments of that parameter on the target page.
  - `scanner/spg/settings.rs::link_embed_params`: An embedsuperpage component with a resolved target page: one Component -> param:<page path>|<param> edge per entry of its params.
  - `scanner/ui.rs::process_ui_document`: The same for a link action on a dashboard or report, and for the query string of an iframe that embeds a scanned page.
  - `scanner/spg/source_logic.rs::write_source_logic`: A page source that sets a parameter of its table or dataflow: Condition (condition_type SourceParam, the value) -> param:<table path>|<param> or param:<page path>|<source id>.<param>. The Condition's DependsOn edges name the components and page parameters the value comes from.
- when absent: Only link actions and embedded pages that carry parameters and whose target resolves produce it. A parameter the table does not declare is a SCANNER_UNRESOLVED_REFERENCE occurrence. On dashboards and reports the parameters of a source are not read.

### ActionSetsParam

An action sets a page parameter: setParamValue, or an action that stores its result there (webAPI, importData, ocr).

- endpoints: Action -> Field
- field_path: always set (The value expression being assigned (for example =model1.fieldB); response when the parameter receives the reply of a webAPI or importData action.)
- meta keys:
  - `actor_kind` (string): action.
  - `actor_id` (string): Action id.
  - `operation` (string): ActionSetsParam.
  - `trigger` (string): Event that fires the action.
  - `reason` (string): Why the edge exists.
  - `target_field` (string): Parameter name.
  - `source_expr` (string): Value expression, or the name of the recognised field.
  - `source_field` (string): The setting that names the parameter: responseToVarName, responseToVarNames or compValues. Absent on setParamValue.
  - `value_source` (string): With source_field: response, recognised field or expression.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A setParamValue action: one Action -> param:<page path>|<param> edge per entry of the action's params.
  - `scanner/spg/settings.rs::link_result`: webAPI / importData with responseToVarName; ocr with responseToVarNames or compValues whose name is a parameter and not a component.
  - `scanner/ui.rs::process_ui_document`: The same on dashboards and reports, for parameters the page declares.
- when absent: Only the action types above produce it. Scripts can set parameters too, and that is not recorded.

### ActionControlsComponent

An action controls a UI component: opens or closes a dialog, shows or hides a component, switches a panel, sets a property or a value.

- endpoints: Action -> Component
- field_path: never set (Not set.)
- meta keys:
  - `actor_kind` (string): action.
  - `actor_id` (string): Action id.
  - `operation` (string): ActionControlsComponent.
  - `trigger` (string): Event that fires the action.
  - `reason` (string): Says whether it opens, closes, shows, hides or switches.
  - `target_component` (string): Id of the component shown or hidden, on showComponent / hideComponent.
  - `dialog` (string): Dialog id, for showDialog and closeDialog.
  - `panel` (string or null): Panel id, for switchPanel; null when unset.
  - `panelbook` (string): Panel book id, for switchPanel.
  - `source_field` (string): The property holding the reference.
  - `json_path` (string): Where in the page JSON the reference is.
  - `source_expr` (string): The property's value, on edges found by property name.
  - `value_source` (string): On ocr edges: recognised field or expression.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: showComponent / hideComponent: one edge per entry of the action's target components.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: showDialog: the dialog component named by the action.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: closeDialog: the nearest dialog around the component the action sits on.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: switchPanel: the action's panel book.
  - `scanner/spg/settings.rs::link_result`: ocr: each component that receives a recognised value.
  - `scanner/ui.rs::process_ui_document`: Dashboards and reports: switchPanel (the panel book), setComponentProperty (the component) and filter (each component in its scope).
  - `scanner/spg/references.rs::link_references`: setComponentProperty / invokeComponentMethod (the component they act on) and scroll (the component scrolled to).
- when absent: Only UI-control action types produce it. A closeDialog outside any dialog has no edge: it closes the dialog in which another page opened this one, and the page does not say which. A showComponent / hideComponent whose target id is not a component of the page produces no edge (the scanner does not create the target, and the store drops an edge to a missing node), and nothing in the graph marks the gap.

### ActionValidates

A form validation action or the validation step of submitData checks a model field.

- endpoints: Action -> Model
- field_path: always set (<model>.<field> that is validated.)
- meta keys:
  - `input_ids` (array): For project form operations, page-local component instance ids that contribute this field or model, in page order. Resolve each as comp:<page>|<id> to inspect its json_path. Overlapping selections include each instance once.
  - `actor_kind` (string): action.
  - `actor_id` (string): Action id.
  - `operation` (string): ActionValidates.
  - `trigger` (string): Event that fires the action.
  - `reason` (string): Why the edge exists.
  - `source_expr` (string): Expression text.
  - `target_model` (string): Model validated.
  - `target_field` (string): Field validated.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: validateForm, legacy validateData, and project submitData with validation enabled (default). Each selected, visible bound input contributes a model edge and a FieldWrite with operation ActionValidates. A nested dialog or canvas requires selection as a root. The draft submitCondition does not suppress validation.
- when absent: No selected bound inputs, disabled action, or validation explicitly disabled for a submission.

### ActionLoadsData

A loadData / resetData style action loads or resets a model, or the components it names.

- endpoints: Action -> Model; Action -> Component
- field_path: set on some edges (Action -> Model: <model>.* (the whole model), or just <model> for refreshModels. Action -> Component: not set.)
- meta keys:
  - `input_ids` (array): For project form operations, page-local component instance ids that contribute this field or model, in page order. Resolve each as comp:<page>|<id> to inspect its json_path. Overlapping selections include each instance once.
  - `actor_kind` (string): action.
  - `actor_id` (string): Action id.
  - `operation` (string): ActionLoadsData.
  - `trigger` (string): Event that fires the action.
  - `reason` (string): Why the edge exists.
  - `target_model` (string): Model loaded, on Action -> Model edges.
  - `target_component` (string): Component loaded or reset, on Action -> Component edges.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: Project resetData uses the selected datasets for dataset and primaryKey. Form recalculation by resetData, newData and loadData clears model keys under each selected root, including hidden children and parts. Nested dialogs and canvases require direct selection. A missing component list defaults to the canvas, an empty list selects nothing.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: resetData, newData, refreshData and loadData link to each selected model with field <model>.* and a companion FieldWrite to field:<model>.* with operation ActionLoadsData.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: refreshModels: the model node of every source it names, or of every source of the page when it names none or 'all', and of the table behind it. field_path is the source id; no FieldWrite edge.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: Each named component without its own submitField also receives a direct edge without field_path when no dataset is selected.
- when absent: Only load, reset or refresh actions produce this edge. A missing target component produces no Component edge. An unsupported form range produces a diagnostic and no load edges. With checked or highlighted rows, loadData stops on a deleted source component. An omitted row selector still permits form recalculation.

### EmbedsPage

A component embeds another page (composition, not a user navigation).

- endpoints: Component -> Page; Component -> Ui
- field_path: always set (Project-relative path of the embedded page.)
- meta: none
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: An embedsuperpage component whose resPath is an index into referenceResources that resolves to a .spg page path: the target Page node is upserted, then Component -> Page.
  - `scanner/ui.rs::process_ui_document`: An iframe on a dashboard or report whose url is the path of a scanned page, dashboard or report.
- when absent: An embed whose target cannot be resolved (or has no resPath) produces no edge; the gap is recorded as a SCANNER_UNRESOLVED_REFERENCE occurrence in the IndexState record scanner_entry:<page path>. One whose path resolves but whose file is not among the scanned files is treated the same way: no edge and no Page node, and the occurrence's detail names the resolved path.

### DependsOn

Overloaded edge. operation = DependsOn: an expression depends on an upstream symbol (component value or property, parameter, user property, system variable, model field). operation = Conditions: a Condition node points at the owner it belongs to (Condition -> owner).

- endpoints: Component -> Component; Component -> Field; Condition -> Action; Condition -> Component; Condition -> Condition; Condition -> Field; Condition -> Model; Condition -> Step; Condition -> Ui
- field_path: always set (For operation = DependsOn: the referenced symbol (for example comp:input2.value, param:param1, $user.id; model:model1.INCOME on a dashboard expression, as written there). On an expression of a table or dataflow the symbol is the name as written there ([alias].[column], joined with dots). For operation = Conditions: the json_path of the condition.)
- meta keys:
  - `actor_kind` (string): component | condition.
  - `actor_id` (string): Component id or condition id.
  - `operation` (string): DependsOn or Conditions.
  - `reason` (string): Says whether the condition belongs to its owner or depends on a symbol.
  - `json_path` (string): Location inside the page JSON.
  - `source_expr` (string): Expression text.
  - `source_field` (string): Property holding the expression (visibleCondition, exp, ...), on component edges.
  - `source_file` (string): Page of the referring component, on component -> component edges.
  - `target_component` (string): Referenced component id.
  - `target_property` (string): Property of the referenced component, when the reference names one.
  - `target_param` (string): Referenced parameter name.
  - `target_user_property` (string): Referenced user property name, on component -> user: edges.
  - `target_system_var` (string): Referenced system variable name, on component -> system: edges.
  - `condition_type` (string): On condition -> owner edges: the condition kind.
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A component expression that references another component (value or property), a parameter, a user property or a system variable: Component -> that symbol, operation DependsOn.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: Every Condition node: Condition -> its owner (component, action or model source), operation Conditions.
  - `scanner/flow.rs::write_flow_logic`: Every filter, join and formula of a table or dataflow: Condition -> the step or table it belongs to (operation Conditions), and -> what each name in it stands for (operation DependsOn). A name is followed back through the steps: to the table column it was read from, or to the Condition that computed it on the way, or to a step whose content is not visible column by column (Sql, Script, FileInput, DbTable).
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: Every symbol a Condition references (component, param, model, user, system): Condition -> that symbol, operation DependsOn.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A model source filter: Condition -> the model's implicit field totalRowCount__, operation DependsOn.
  - `scanner/ui.rs::process_ui_document`: Every expression on a dashboard or report: Condition -> its owner (component, action, or the page for source filters and custom fields), operation Conditions; and Condition -> every field, model, component, parameter and user property it names, operation DependsOn. Condition -> Condition is a report cell that uses another cell, or an expression that uses a custom field or a data item of the same component.
  - `scanner/ui.rs::process_ui_document`: One Component -> Component, Component -> parameter or user property edge per pair, over all expressions of the component.
  - `scanner/spg/references.rs::link_references`: A component property outside the expression list above that names a component, a parameter, a user property or a system variable.
- when absent: Only symbols the expression parser recognises (component, param, user, system, model field) produce edges; other text is not tracked.

### DataflowInput

Dataflow lineage: a model takes another model as input (Model -> its input model). Also the local-model-to-table link of a page source.

- endpoints: Model -> Model
- field_path: always set (Path of the input table as written in the referring metadata.)
- meta: none
- produced by:
  - `scanner/tbl.rs::process_tbl_file_from_string`: A dataflow .tbl: each node's moduleTablePath, and each entry of properties.depends, becomes DataflowInput to that table file.
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A dataflow embedded in a page: each node's moduleTablePath. A dwtable page source: local model -> the physical table it is bound to.
  - `scanner/ui.rs::process_ui_document`: A dataflow defined inside a dashboard or report: each node's moduleTablePath whose table file was scanned.
- when absent: A path that leads to no scanned .tbl file produces no edge; the scan records it as SCANNER_UNRESOLVED_REFERENCE. Model-level only; for columns see DerivesFrom, for the steps in between see DataflowInternal.

### DataflowOutput

Reverse of the page-source binding: a physical table points back at the local model bound to it.

- endpoints: Model -> Model
- field_path: always set (Path of the table as declared by the page source.)
- meta: none
- produced by:
  - `scanner/spg.rs::process_spg_file_from_value_with_identity`: A dwtable page source: physical table -> local model, written next to the DataflowInput in the other direction so a walk can go from the table back to the page source.
- when absent: Only dwtable page sources produce it; a dataflow's own output is OutputsTo.

### OutputsTo

A table file names the database table that holds its data (dbTableName).

- endpoints: Model -> Model
- field_path: always set (Name of the table in the database.)
- meta: none
- produced by:
  - `scanner/tbl.rs::process_tbl_file_from_string`: A .tbl with a non-empty properties.dbTableName (App or DataFlow): table file -> model:db:<datasource>/<schema>.<dbTableName>. Files that name the same database table point at the same node. For a DataFlow this is the table it writes; for an App it is the table it describes.
- when absent: A table without a dbTableName has no output table, and so no OutputsTo edge.

### FieldAlias

From a column of a page source to the same column of the table file behind it (field:app/order.spg|model1.order_no -> field:data/tables/sales/orders.tbl|order_no).

- endpoints: Field -> Field
- field_path: always set (<source id>.<dbfield> on the from side.)
- meta: none
- produced by:
  - `scanner/spg.rs::add_model_read_with_scope`: A read through a local model whose source maps to a physical table: local field -> physical field, written next to the read edge.
  - `scanner/spg.rs::add_model_write_with_scope`: The same for writes, validations and loads through a local model.
- when absent: The page source is a dataflow defined in the page, its table path leads to no scanned file, or the table has no such column: a custom field of the page, a platform value such as totalRowCount__, or a leftover name, which the scan records as SCANNER_UNRESOLVED_REFERENCE. This is the only stored field-to-field relation; multi-hop field lineage is computed at query time, not stored.

### OpensPage

A portal lists a page in its menu. The portal's type decides the device. Navigation from inside a page is ActionNavigates.

- endpoints: Ui -> Ui; Ui -> Page
- field_path: always set (Project-relative path of the listed page.)
- meta keys:
  - `device` (string, always present): desktop when the portal is a .tpg, mobile when it is a .mpg. The page's own file name says nothing about the device.
  - `menu_path` (array, always present): Menu captions from the top of the portal down to the page.
  - `visibility` (string, always present): visible, hidden (the entry or a menu above it is switched off) or conditional.
  - `visible_conditions` (array): When conditional: the expressions that must all hold, outermost menu first.
  - `via_folder` (string): Folder path, when the portal mounts a whole folder rather than this page.
- produced by:
  - `scanner/ui.rs::process_ui_document`: Every resPath in the portal's resourceRoot tree that is a scanned page; a folder gives one edge per scanned page in it. A page listed twice has two edges.
- when absent: A menu entry whose file was not scanned, or is not a page (.html, .fapp, ...), has no edge; it is a SCANNER_UNRESOLVED_REFERENCE occurrence in scanner_entry:<portal path>. In a mounted folder, only scanned page types are listed.

### SetsParam

Declared in the enum, never written by the scanner. Parameter assignment is stored as ActionSetsParam; parameter passing as PassesParam.

- emitted by the scanner: no

### DataflowInternal

What a dataflow step takes as input: another step of the same dataflow, a table file, or a table in a database (Step -> its input).

- endpoints: Step -> Step; Step -> Model
- field_path: set on some edges (For a table: its path or name as written. Absent between steps.)
- meta keys:
  - `position` (number, always present): Position among the inputs, from 1. A LeftJoin keeps all rows of its left input; read which one that is from joins on the Step.
- produced by:
  - `scanner/flow.rs::write_flow_logic`: Every step of every dataflow.
- when absent: A step that reads nothing from the project (Sql, FileInput) has none. A table path that leads to no scanned file gives no edge; it is a SCANNER_UNRESOLVED_REFERENCE occurrence.

### DerivesFrom

Where the value of a dataflow's output column comes from (output column -> source). It skips the steps in between.

- endpoints: Field -> Field; Field -> Condition; Field -> Step
- field_path: always set (<step alias>.<column> at which the value enters the dataflow or is computed. It tells two reads of the same table apart. For a table's own formula: the column name.)
- meta: none
- produced by:
  - `scanner/flow.rs::write_flow_logic`: Column -> table column: the value is passed on unchanged (it may be renamed, cleaned or converted on the way, see changes on the Step). Column -> Condition: a formula, aggregation, split or pivot computes it; the Condition's DependsOn edges lead on. Column -> Step: it comes out of an Sql, Script, FileInput or DbTable step.
  - `scanner/spg/source_logic.rs::write_source_logic`: A custom field of a page source -> the Condition that computes it.
- when absent: A column stored in a database table without a dataflow has none. A column with several edges is filled from several places: the branches of a Union, or joined inputs. A broken column gives none and is a SCANNER_UNRESOLVED_REFERENCE occurrence.

### DimensionTable

The column holds keys of this dimension table (column -> table). An expression such as [customer].[phone] looks the phone up there.

- endpoints: Field -> Model
- field_path: always set (Path of the dimension table as written.)
- meta: none
- produced by:
  - `scanner/flow.rs::write_flow_logic`: Every column of a table file or dataflow with a dimensionPath whose table file was scanned.
- when absent: The column names no dimension table, or its path leads to no scanned file (a SCANNER_UNRESOLVED_REFERENCE occurrence).

### ExecutesScript

A page's script action runs a function that a custom.ts binds to the page.

- endpoints: Action -> Script
- field_path: always set (Name of the function.)
- meta keys:
  - `page_key` (string): The key in the script's CustomJS map that applies to the page: its absolute path, its file name, its extension or *. CustomActions when the file exports the function directly, outside that map.
- produced by:
  - `scanner/script.rs::process_script_links`: An action of type script. Looks in the custom.ts of the page's own app and in public/hooks/custom.ts. A key for the page itself (path, else file name) wins over its extension, which wins over *, which wins over a CustomActions exported outside the CustomJS map; for equal keys the app's file wins.
- when absent: A function that neither file binds to the page, or a file whose bindings cannot be read, gives no edge; it is a SCANNER_UNRESOLVED_REFERENCE occurrence in scanner_entry:<page path>. A page embedded in a page of another app runs with that app's custom.ts instead; the edge describes the page opened on its own. The platform's own sysdata scripts are not scanned.

### LinksScript

A webAPI action, a dataflow Script node or a script import points at a backend script.

- endpoints: Action -> Script; Model -> Script; Script -> Script
- field_path: set on some edges (Name of the function that runs: the url's method parameter or execute for webAPI; onProcessScriptNode or onProcessData for a dataflow. Absent for an import, and when the name is only known at run time.)
- meta keys:
  - `call` (string): webAPI, dataflow or import.
  - `node_id` (string): For a dataflow: id of the Script node in it.
- produced by:
  - `scanner/script.rs::process_script_links`: webAPI: the url's path is a script of this project. Dataflow: data/script/<scriptName>.action.ts, unless the node holds its script inline. Import: resolved from the importing script's folder.
- when absent: A url that names a host, is computed at run time or points outside the project gives no edge, nor does a script without source; each is a SCANNER_UNRESOLVED_REFERENCE occurrence in scanner_entry:<file path>. An edge can also come with such an occurrence, when the script exists but does not export the function. Calls made inside script code (fetch, require) are not read.

## Interpretation rules

- **static-only**: The graph holds static metadata only. Runtime facts (whether a parameter is actually passed, whether a table has rows, what a user sees right now) cannot be read from it. Say 'cannot be determined from the graph' instead of guessing.
- **hidden-is-configuration**: A component with a visibleCondition is shown only while that expression holds; one with a disableCondition is locked while that expression holds. That is intended behaviour, not a rendering fault; do not report it as a defect.
- **absent-edge-is-not-absent-relation**: A missing edge does not always mean the relation does not exist. Check the edge type's absent_when: unresolved navigation or embed targets (recorded in the page's scanner_entry record) and unrecognised expression text produce no edge.
- **tables-are-found-by-name**: Questions name a table by its file name or by its database table. Match m.name for the file name, and expect several rows: files in different folders can share a name and hold different columns, so say which path you answer about. For a database table, match the node with modelType DatabaseTable and follow OutputsTo backwards to the files.
- **dangling-page**: A Page node with no Contains edge is not necessarily a reference to a missing file: a scanned page with no canvas has none either. In a project scan every Page node is backed by a scanned file, which has an IndexState record with key 'file_state:<path>'; a link or embed to a page that does not exist produces no Page node (see absent_when of ActionNavigates and EmbedsPage). A graph built by an older scanner version may still hold Page nodes without that record until its next scan, which removes them.
- **depends-on-is-overloaded**: DependsOn has two meanings, told apart by meta.operation: 'Conditions' means the Condition node belongs to its owner (Condition -> owner); 'DependsOn' means the source depends on the target symbol.
- **field-write-is-not-always-a-write**: FieldWrite edges are written next to Writes, ActionWrites, ActionValidates and ActionLoadsData. Read meta.operation before calling one a write: ActionValidates is a validation, ActionLoadsData (target field:<model>.*) is a load or reset.
- **field-nodes-include-symbols**: Field nodes include page parameters (param:), user properties (user:) and system variables (system:), not only table fields (field:). The id prefix tells them apart and is authoritative; Newly scanned parameter nodes have meta.kind = param; the node alone does not prove a parameter declaration.
- **field-path-varies**: r.field_path does not mean the same thing on every edge type: usually <model>.<field>, but an expression on PassesParam / ActionSetsParam, a page path on ActionNavigates / EmbedsPage, a table path on DataflowInput / DataflowOutput. See each edge type's field_path_meaning.
- **actions-run-in-order**: When an event fires, the component's actions with that triggerType run in meta.order, each after the previous one succeeded. Only an action with enabled "condition" can change this, through waitPrev and waitStatus. Actions with enabled "false" are skipped and take no part in the order. Read order, enabled, conditionExp, waitPrev, waitStatus and title together before describing the steps of a button.
- **row-scope-of-updates**: updateData and deleteData touch only the rows that settings.dataRange names: currentRow (also the default, filled in when the page leaves it out), checked, highlight, primaryKey (the rows whose key equals settings.primaryKeyFieldValues) or resultset (every row of the data set after its filters). Always state it when you describe such an action.
- **switched-off-settings-are-left-out**: On .spg pages and dashboards the platform ignores a condition whose switch is not on: visibleCondition needs visible = condition, disableCondition needs disable = condition, conditionExp needs enabled = condition, validExp needs validEnabled. The editor keeps the unused text in the file; the graph leaves it out, so every condition you find is in force.
- **model-filters-are-conditions**: Filters configured on a model are Condition nodes owned by that model (DependsOn edge with meta.operation = Conditions, json_path starting with sources[...].filter). Read their raw_expr for the filter fields and values. A row must match all filters of a source, unless their meta has combined_with OR: then one match is enough. Filters with condition_type AutoFilter are not written as an expression in the page: the input component they depend on filters the column by its value, in addition to the other filters, and does nothing while it is empty or hidden.
- **portals-list-pages-and-decide-the-device**: An incoming OpensPage edge with meta.visibility other than hidden means a portal menu lists the page; meta.device on that edge says desktop or mobile, and a page listed by both kinds of portal is on both. File names and suffixes such as _H5 say nothing about the device. A page without such an edge is not unpublished or unused: business systems built from .spg pages leave many pages out of the portal on purpose and open them from another page (ActionNavigates, EmbedsPage) or by a direct link. Treating 'listed by a portal' as 'published' is a convention of some projects, for example a search over dashboards; do not assume it.
- **embedded-and-opened-pages**: EmbedsPage and ActionNavigates are different facts. An embedded page is part of the page that shows it; an opened page is one the user goes to by an action. Never report one as the other, and never derive either from a similar file name or from an entry in referenceResources: a removed or switched-off action and a target that does not resolve have no edge. A page that a portal does not list can still open from a listed one (portal -OpensPage-> page -Contains-> component -Triggers-> action -ActionNavigates-> target); report that separately from being listed. The graph keeps these edges when the menu or the component is hidden, and keeps the evidence beside them: visibility and visible_conditions on OpensPage, properties.visible ("true", "false" or "condition") and visibleCondition on the component and on every component that contains it. Whether a hidden one counts is for the reader to decide. In an embedded address ${...} marks an expression and anything else is literal text; a value passed by an action is an expression.
- **expressions-are-not-metrics**: A dashboard or report expression is a fact about that page: what it computes, from which fields, under which filters. The graph does not say which expressions are business metrics or whether two expressions mean the same metric. For the full calculation, combine the expression's own Condition node, the ComponentFilter and HavingFilter conditions next to it, the SourceFilterExp conditions of its source, and the filter controls that reach it.
- **scripts-are-listed-not-read**: Script nodes and their ExecutesScript / LinksScript edges say that a script exists and who points at it. Nothing in the scan says what a script reads, writes or changes: a script without further edges is not known to be harmless, and a page whose script action is bound may still have its components changed at run time.

## Example queries

- Which model fields do components read:
  `MATCH (a:Node)-[r:Reads]->(b:Node) RETURN a.id, b.id, r.field_path`
- Which nodes carry a visibleCondition:
  `MATCH (n:Node) WHERE n.meta CONTAINS 'visibleCondition' RETURN n.id`
- Which actions write which fields (filter FieldWrite by operation):
  `MATCH (a:Node)-[r:FieldWrite]->(f:Node) WHERE r.meta CONTAINS '"operation":"ActionWrites"' RETURN a.id, f.id`
- Which page does each link action open:
  `MATCH (a:Node)-[r:ActionNavigates]->(p:Node) RETURN a.id, p.id`
- What does a button do: its actions, then what each one touches (replace the id; sort the rows by order in meta):
  `MATCH (c:Node)-[:Triggers]->(a:Node)-[r]->(t:Node) WHERE c.id = 'comp:app/order.spg|button1' RETURN a.name, a.meta, type(r), t.id, r.field_path`
- Which inputs must the user fill in, with their labels:
  `MATCH (c:Node) WHERE c.node_type = 'Component' AND c.meta CONTAINS '"notNull":"true"' RETURN c.id, c.meta`
- Which actions are switched off:
  `MATCH (c:Node)-[:Triggers]->(a:Node) WHERE a.meta CONTAINS '"enabled":"false"' RETURN c.id, a.id, a.meta`
- What is a column that a page uses called, and how is it defined (replace the id):
  `MATCH (u:Node)-[:FieldAlias]->(d:Node) WHERE u.id = 'field:app/order.spg|model1.order_no' RETURN d.id, d.name, d.meta`
- Which script function does each page action call:
  `MATCH (a:Node)-[r:LinksScript|ExecutesScript]->(s:Node) WHERE a.node_type = 'Action' RETURN a.id, s.path, r.field_path`
- Which tables does each dataflow read from:
  `MATCH (m:Node)-[r:DataflowInput]->(t:Node) RETURN m.id, t.id, r.field_path`
- Which files define a table, by name (replace the name):
  `MATCH (m:Node) WHERE m.node_type = 'Model' AND m.name = 'orders' RETURN m.id, m.path`
- Which files keep their data in the same database table:
  `MATCH (m:Node)-[:OutputsTo]->(d:Node) RETURN d.id, m.id`
- Which dashboards and reports use a table (replace the name):
  `MATCH (u:Node)-[r:UiToTable]->(m:Node) WHERE m.name = 'orders' RETURN u.id, m.path, r.field_path`
- Which expressions use a field, and where (replace the id):
  `MATCH (c:Node)-[:DependsOn]->(f:Node) WHERE c.node_type = 'Condition' AND f.id = 'field:data/tables/sales/orders.tbl|amount' RETURN c.id, c.meta`
- Which pages do portals list, and on which device:
  `MATCH (p:Node)-[r:OpensPage]->(t:Node) RETURN p.id, t.id, r.meta`
- Which reports or pages does a dashboard embed, through which component (for the reverse, filter on t.path instead):
  `MATCH (d:Node)-[:Contains]->{1,30}(c:Node)-[:EmbedsPage]->(t:Node) WHERE d.node_type IN ['Ui', 'Page'] AND d.path = 'ana/sales.dash' RETURN DISTINCT d.path, c.id, c.meta, t.path`
- Which pages open from a dashboard by an action (for the reverse, filter on t.path instead):
  `MATCH (d:Node)-[:Contains]->{1,30}(c:Node)-[:Triggers]->(a:Node)-[n:ActionNavigates]->(t:Node) WHERE d.node_type IN ['Ui', 'Page'] AND d.path = 'ana/sales.dash' RETURN DISTINCT d.path, c.id, c.meta, a.id, a.meta, t.path, n.meta`
- Which parameters does an action or an embedding component pass, and with which values:
  `MATCH (s:Node)-[r:PassesParam]->(f:Node) WHERE s.id = 'comp:ana/sales.dash|iframe1' RETURN f.path, f.name, r.field_path`
- Is a component, or anything around it, hidden or shown on a condition:
  `MATCH (h:Node)-[:Contains]->{0,30}(c:Node) WHERE c.id = 'comp:ana/sales.dash|iframe1' AND h.meta CONTAINS '"visible":' RETURN DISTINCT h.id, h.meta`
- Which pages open with one click from a page that a portal lists, with the visibility of the menu (o.meta) and the component (c.meta):
  `MATCH (p:Node)-[o:OpensPage]->(d:Node)-[:Contains]->{1,30}(c:Node)-[:Triggers]->(a:Node)-[:ActionNavigates]->(t:Node) RETURN DISTINCT p.path, o.meta, d.path, c.id, c.meta, a.id, t.path`
- Which filters are configured on models:
  `MATCH (c:Node) WHERE c.node_type = 'Condition' AND c.id CONTAINS '#filter#' RETURN c.id, c.meta`

## GQL dialect notes

- Several edge types are written [:Reads|Triggers] (no colon before the second name).
- Use the CONTAINS / STARTS WITH operators or =~ (the regex must match the whole value); there is no CONTAINS() function.
- Pattern predicates such as NOT (n)--() are not supported; write NOT EXISTS { MATCH (n)--() }.
- A path of several steps needs an upper bound: -[:DataflowInput*1..5]->. Without one the query is rejected.
- Write a path from the node you know: MATCH (m:Node)<-[:Reads*1..3]-(u:Node) WHERE m.id = '...'. The same path written towards that node gives the same rows; a simple query is turned around for you, one with OPTIONAL MATCH, WITH, collect() or a path variable is not and can take seconds.
- meta is JSON text, not a map: return it to read it, filter it with CONTAINS; n.meta.exp is a syntax error.
- Match project nodes as (n:Node). The graph also holds IndexState records; match those as (s:IndexState) with s.key and s.value (JSON text), see the index records in the schema.
