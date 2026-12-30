"""向图投影注入错误，检查对照工具能否区分缺失和证据不足。"""

import collections
import unittest

from compare import Graph, compare_page, compare_table, difference


class ComparisonTests(unittest.TestCase):
    def setUp(self):
        self.graph = Graph.__new__(Graph)
        self.graph.links = collections.defaultdict(set)
        self.graph.parameters = {}
        self.graph.children = collections.defaultdict(dict)

    def checks(self):
        page = {
            "properties": [
                {
                    "owners": [{"id": "go.a", "type": "action", "kind": "node"}],
                    "name": "value",
                    "references": [{"kind": "field", "id": "src.qty", "property": "value"}],
                }
            ]
        }
        return [status for status, _ in compare_page(self.graph, "p.spg", {}, page)]

    def test_only_the_right_action_read_can_satisfy_a_read(self):
        field = "field:p.spg|src.qty"
        actor = "action:p.spg|go|a"
        self.graph.add("ActionReads", actor + "@2", field)
        self.assertEqual(self.checks(), [False])
        self.graph.add("FieldWrite", actor, field)
        self.assertEqual(self.checks(), [False, None])
        self.graph.add("ActionReads", actor, field)
        self.assertEqual(self.checks(), [True, None])

    def test_read_at_a_different_setting_does_not_satisfy_this_one(self):
        actor, target = "action:p.spg|go|a", "field:p.spg|src.qty"
        self.graph.add("ActionReads", actor, target, "conditionExp")
        self.assertEqual(self.checks(), [False])
        self.graph.add("ActionReads", actor, target, "value")
        self.assertEqual(self.checks(), [True])

    def test_same_count_cannot_mask_a_replaced_or_repeated_issue(self):
        self.assertEqual(difference(["a", "b", "b"], ["a", "c", "b"]), {"b": 1})
        with self.assertRaises(SystemExit):
            difference(["a"], {"old": 1})

    def test_all_outputs_require_the_exact_table_column_and_relation(self):
        column = {"name": "price", "stored": "price"}
        nodes = [{"id": "t", "type": "ModelTable", "columns": [column]}]
        for name in ["one", "two"]:
            nodes.append(
                {
                    "id": name,
                    "type": "Output",
                    "inputs": ["t"],
                    "columns": [{"name": name, "stored": name, "from": ["t", "price"]}],
                }
            )

        def results():
            written = {"dataFlow": {"nodes": {"t": {"path": "$DATA:/orders.tbl"}}}}
            return [ok for ok, _ in compare_table(self.graph, "r.tbl", written, {"nodes": nodes})]

        actor, target = "field:r.tbl|one", "field:data/tables/orders.tbl|price"
        self.graph.add("Reads", actor, target)
        self.graph.add("DerivesFrom", actor, "field:other/orders.tbl|price")
        self.graph.add("DerivesFrom", actor, "field:data/tables/orders.tbl|wrong")
        self.assertEqual(results(), [False, False])
        self.graph.add("DerivesFrom", actor, target)
        self.assertEqual(results(), [True, False])
        nodes.append({"id": "u", "type": "Union", "columns": [dict(column, **{"from": ["t", "price"]})]})
        nodes[1]["columns"][0]["from"] = ["u", "price"]
        self.assertEqual(results(), [None, True, False])

    def test_formula_needs_a_target_and_cannot_pass_on_count(self):
        source = {"id": "t", "type": "ModelTable", "columns": [{"name": "qty", "stored": "Q"}]}
        calc = {
            "id": "c",
            "type": "Compute",
            "inputs": ["t"],
            "columns": [{"name": "tax", "stored": "tax", "expression": "qty", "references": ["qty"]}],
        }

        def results():
            written = {"dataFlow": {"nodes": {"t": {"path": "orders.tbl"}}}}
            return [ok for ok, _ in compare_table(self.graph, "r.tbl", written, {"nodes": [source, calc]})]

        owner = "cond:r.tbl|c#column.tax#0"
        self.graph.add("DependsOn", owner, "field:orders.tbl|wrong")
        self.assertEqual(results(), [False])
        self.graph.add("DependsOn", owner, "field:orders.tbl|Q")
        self.assertEqual(results(), [True])
        calc["inputs"] = []
        self.assertEqual(results(), [None])


if __name__ == "__main__":
    unittest.main()
