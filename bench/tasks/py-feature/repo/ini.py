"""Tiny INI parser."""


class ParseError(ValueError):
    def __init__(self, line_no, msg):
        super().__init__(f"line {line_no}: {msg}")
        self.line_no = line_no


def parse_ini(text: str) -> dict:
    """Parse INI text into {section: {key: value}}.

    Rules:
    - Blank lines and lines whose first non-space char is ';' or '#' are ignored.
    - '[name]' starts a section; surrounding whitespace in the name is stripped.
      Keys before any section go in section "" (empty string), which exists only if there are such keys.
    - 'key = value' or 'key: value' (first '=' or ':' wins). Key and value are stripped.
      Keys are case-insensitive: store them lower-cased.
    - Values wrapped in matching double quotes have the quotes removed (inner text kept verbatim).
    - Inline comments: ' ;' or ' #' (space then comment char) ends the value, unless the value is quoted.
    - A line starting with whitespace continues the previous value: append '\\n' + stripped line.
    - Repeating a section merges into it; repeating a key overwrites it.
    - Anything else (e.g. a line without '=' or ':', or an unterminated '[') raises
      ParseError with the 1-based line number.
    """
    raise NotImplementedError
