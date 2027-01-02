"""Tests `ask` and `fill` of conformance.py: python3 scripts/record/conformance_test.py"""

import inspect
import re
import unittest

import common
import conformance

FILE = """# About.
@recorded 2027-01-01T00:00:00Z 10.44 REC_DB.REC_SCHEMA

== a.one
+ SET x = 1
@unordered
> SELECT 'p\u2028q'
  FROM ~t
columns [["OLD","DATE",true]]
row ["1"]

== a.two
> SELECT 2
"""
ANSWER = {"columns": [["A", "DATE", True]], "rows": [["x\u2028'y"], [None]]}
ONE = [["SET x = 1", None], ["SELECT 'p\u2028q'\nFROM ~t", ANSWER]]


class Conformance(unittest.TestCase):
    def test_ask_sends_the_cases_without_their_answers(self):
        sql = conformance.ask(FILE, "SNOWMOCK_TRIAL", [])
        cases = sql.split("$$")[3]
        self.assertEqual(
            cases.strip().split("\n"),
            ["@recorded 2027-01-01T00:00:00Z 10.44 REC_DB.REC_SCHEMA", "== a.one", "+ SET x = 1", "@unordered", "> SELECT 'p\u2028q'", "  FROM ~t", "== a.two", "> SELECT 2"][1:],
        )
        self.assertEqual(sql.count("$$"), 4)
        self.assertRegex(sql, r"CALL RECORD_CASES\('SNOWMOCK_TRIAL', 'SNOWMOCK_RECORD_[0-9A-F]{8}', \$\$")
        names = {re.search(r"SNOWMOCK_RECORD_[0-9A-F]{8}", conformance.ask(FILE, "SNOWMOCK_TRIAL", []))[0] for _ in range(5)}
        self.assertEqual(len(names), 5)

    def test_the_body_takes_the_same_names_as_the_scripts(self):
        # Each checks for itself: the body is sent to the account, and nothing vouches there for what calls it.
        of_schema, of_database = (re.search(rf"!/\^(.*)\$/\.test\({name}\)", conformance.BODY.read_text())[1] for name in ("NAME", "IN_DATABASE"))
        self.assertEqual(of_schema, "SNOWMOCK_RECORD_[0-9A-F]{8}")
        self.assertRegex(common.run_name(), rf"^{of_schema}$")
        self.assertIn(f'r"{of_database}", database', inspect.getsource(conformance.ask))

    def test_ask_takes_some_cases(self):
        sql = conformance.ask(FILE, "SNOWMOCK_TRIAL", ["a.two"])
        self.assertNotIn("a.one", sql)
        for args in [(FILE, "SNOWMOCK_TRIAL", ["a.three"]), (FILE, "MY_DB", []), (FILE, "SNOWMOCK_A$$B", []), (FILE + "  $$\n", "SNOWMOCK_TRIAL", [])]:
            with self.assertRaises(SystemExit):
                conformance.ask(*args)

    def test_fill_replaces_the_answers_of_its_cases_only(self):
        out = conformance.fill(FILE, {"a.one": ONE})
        self.assertEqual(out, FILE.replace('[["OLD","DATE",true]]\nrow ["1"]', '[["A","DATE",true]]\nrow ["x\u2028\'y"]\nrow [null]'))
        self.assertEqual(conformance.fill(out, {"a.one": ONE}), out)
        out = conformance.fill(FILE, {"a.two": [["SELECT 2", {"error": ["904", "42000", "a\nb"]}]]})
        self.assertTrue(out.endswith('> SELECT 2\nerror ["904","42000","a\\nb"]\n'))

    def test_fill_refuses_answers_that_do_not_fit(self):
        for two in ([["SELECT 3", ANSWER]], [["SELECT 2", ANSWER]] * 2, [], [["SELECT 2", None]]):
            with self.assertRaises(SystemExit, msg=str(two)):
                conformance.fill(FILE, {"a.two": two})
        with self.assertRaises(SystemExit):
            conformance.fill(FILE, {"a.one": [["SET x = 1", {"error": ["1", "2", "3"]}], ONE[1]]})


if __name__ == "__main__":
    unittest.main()
