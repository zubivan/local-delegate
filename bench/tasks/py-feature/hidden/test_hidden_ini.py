import unittest
from ini import parse_ini, ParseError


class H(unittest.TestCase):
    def test_basic(self):
        self.assertEqual(parse_ini("a=1\n[S]\nB : two\n"), {"": {"a": "1"}, "S": {"b": "two"}})

    def test_comments_quotes(self):
        t = "; c\n# c\n[x]\nk = v ; tail\nq = \"a ; b\"\nh = v#notcomment\n"
        self.assertEqual(parse_ini(t), {"x": {"k": "v", "q": "a ; b", "h": "v#notcomment"}})

    def test_continuation_merge(self):
        t = "[a]\nk=1\n  more\n[b]\nz=0\n[ a ]\nk2 = x\nk = 9\n"
        self.assertEqual(parse_ini(t), {"a": {"k": "9", "k2": "x"}, "b": {"z": "0"}})
        self.assertEqual(parse_ini("[a]\nk=1\n  more\n")["a"]["k"], "1\nmore")

    def test_errors(self):
        for bad, ln in (("[a]\nnoequals\n", 2), ("x=1\n[broken\n", 2)):
            with self.assertRaises(ParseError) as cm:
                parse_ini(bad)
            self.assertEqual(cm.exception.line_no, ln)

    def test_first_separator(self):
        self.assertEqual(parse_ini("url = http://x:80/a=b")[""]["url"], "http://x:80/a=b")
