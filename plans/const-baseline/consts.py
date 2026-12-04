#!/usr/bin/env python3
"""Find every `const` in a set of Staple sources and classify its initializer.

usage: consts.py OUT.jsonl NAME=PATH...  (or @LIST with one NAME\tPATH per line)

Each record: input, line, name, annotation, initializer, kind, where kind is
"literal" when decision 8's fast path covers it, else "computed".
"""
import json
import re
import sys

CONST = re.compile(r"^(?P<indent>[ \t]*)(?:pub\s+)?const\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)\s*(?::\s*(?P<annotation>[^=]+?))?\s*=\s*(?P<rest>.*)$")

TOKEN = re.compile(r"""
    (?P<ws>\s+)
  | (?P<comment>//[^\n]*)
  | (?P<float>[0-9][0-9_]*\.[0-9][0-9_]*(?:[eE][+-]?[0-9_]+)?(?:_?f(?:32|64))?|[0-9][0-9_]*[eE][+-]?[0-9_]+(?:_?f(?:32|64))?|[0-9][0-9_]*_?f(?:32|64))
  | (?P<int>0x[0-9A-Fa-f_]+(?:_?[iu](?:8|16|32|64|size))?|0b[01_]+(?:_?[iu](?:8|16|32|64|size))?|0o[0-7_]+(?:_?[iu](?:8|16|32|64|size))?|[0-9][0-9_]*(?:_?[iu](?:8|16|32|64|size))?)
  | (?P<char>b?'(?:\\.|[^'\\])+')
  | (?P<string>b?"(?:\\.|[^"\\])*")
  | (?P<name>[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*)
  | (?P<op>::|[-+*/%(),:<>=!&|^.\[\]{}?;@$~])
""", re.VERBOSE)

NUMERIC = {"I8", "I16", "I32", "I64", "ISize", "U8", "U16", "U32", "U64", "USize", "F32", "F64"}


def tokens(text):
    out = []
    position = 0
    while position < len(text):
        match = TOKEN.match(text, position)
        if not match:
            return None
        position = match.end()
        kind = match.lastgroup
        if kind in ("ws", "comment"):
            continue
        out.append((kind, match.group()))
    return out


class Fast:
    """Recognizes decision 8's grammar:
    e := atom | e (+|-|*) e        (integers only, not checked here)
    atom := literal | - atom | from_bits literal | name | ( e ) | ( e, ... ) | ( n: e, ... )
    """

    def __init__(self, toks, const_names):
        self.toks = toks
        self.i = 0
        self.const_names = const_names

    def peek(self, offset=0):
        index = self.i + offset
        return self.toks[index] if index < len(self.toks) else (None, None)

    def take(self):
        token = self.peek()
        self.i += 1
        return token

    def expression(self):
        if not self.atom():
            return False
        start = self.i
        while self.peek() in (("op", "+"), ("op", "-"), ("op", "*")):
            self.take()
            if not self.atom():
                return False
        # Only integer arithmetic folds without a build.
        if self.i > start + 1 and any(kind == "float" for kind, _ in self.toks):
            return False
        return True

    def atom(self):
        kind, text = self.peek()
        if kind in ("int", "float", "char", "string"):
            self.take()
            return True
        if (kind, text) == ("op", "-"):
            self.take()
            return self.atom()
        if kind == "name":
            last = text.split(".")[-1]
            if last == "from_bits" or text.startswith("__f32_from_bits") or text.startswith("__f64_from_bits"):
                self.take()
                return self.peek()[0] == "int" and bool(self.take())
            self.take()
            parts = text.split(".")
            if len(parts) == 1:
                return text in self.const_names
            return parts[0] in NUMERIC or parts[-1] in self.const_names
        if (kind, text) == ("op", "("):
            self.take()
            if self.peek() == ("op", ")"):
                self.take()
                return True
            while True:
                if self.peek()[0] == "name" and self.peek(1) == ("op", ":"):
                    self.take()
                    self.take()
                if not self.expression():
                    return False
                kind, text = self.take()
                if text == ")":
                    return True
                if text != ",":
                    return False
                if self.peek() == ("op", ")"):
                    self.take()
                    return True
        return False

    def whole(self):
        return self.expression() and self.i == len(self.toks)


def initializer(lines, index, indent, rest):
    body = [rest]
    j = index + 1
    while j < len(lines):
        line = lines[j]
        stripped = line.strip()
        if not stripped:
            break
        line_indent = len(line) - len(line.lstrip())
        if line_indent <= len(indent) and not stripped.startswith((")", "}", "]")):
            break
        body.append(line)
        j += 1
    return "\n".join(body).strip()


def scan(name, path):
    try:
        lines = open(path, encoding="utf-8").read().splitlines()
    except (OSError, UnicodeDecodeError):
        return []
    found = []
    for index, line in enumerate(lines):
        match = CONST.match(line)
        if match:
            found.append((index, match))
    const_names = {match.group("name") for _, match in found}
    records = []
    for index, match in found:
        text = initializer(lines, index, match.group("indent"), match.group("rest"))
        toks = tokens(text)
        literal = toks is not None and Fast(toks, const_names).whole()
        records.append(dict(input=name, line=index + 1, name=match.group("name"),
                            annotation=(match.group("annotation") or "").strip() or None,
                            initializer=text, kind="literal" if literal else "computed"))
    return records


def main():
    out = sys.argv[1]
    pairs = []
    for argument in sys.argv[2:]:
        if argument.startswith("@"):
            for line in open(argument[1:]):
                if line.strip():
                    pairs.append(tuple(line.rstrip("\n").split("\t", 1)))
        else:
            pairs.append(tuple(argument.split("=", 1)))
    with open(out, "w") as handle:
        for name, path in pairs:
            for record in scan(name, path):
                handle.write(json.dumps(record) + "\n")


if __name__ == "__main__":
    main()
