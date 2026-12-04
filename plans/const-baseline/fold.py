#!/usr/bin/env python3
"""Expand every input that has a `const` and record what each one folds to today.

usage: fold.py STAPLE STDLIB IN.jsonl PATHS.tsv OUT.jsonl

Adds to each record from consts.py:
  folded   - the right-hand side `staple expand` prints for the const, or None
  status   - "folds", or "fails" with the diagnostic at the const's line
  untyped  - no annotation and the folded value has no suffix or ascription
  i32      - for an untyped integer: whether the folded value fits in I32
  steps    - for integer-literal arithmetic: whether every intermediate result
             fits the type the trapping build would compute at (None if not
             simple arithmetic)
"""
import json
import re
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

RANGES = {
    "i8": (-2**7, 2**7 - 1), "i16": (-2**15, 2**15 - 1), "i32": (-2**31, 2**31 - 1),
    "i64": (-2**63, 2**63 - 1), "isize": (-2**63, 2**63 - 1),
    "u8": (0, 2**8 - 1), "u16": (0, 2**16 - 1), "u32": (0, 2**32 - 1),
    "u64": (0, 2**64 - 1), "usize": (0, 2**64 - 1),
}
TYPES = {name.upper() if name[0] == "i" else name.upper(): name for name in RANGES}
TYPES = {"I8": "i8", "I16": "i16", "I32": "i32", "I64": "i64", "ISize": "isize",
         "U8": "u8", "U16": "u16", "U32": "u32", "U64": "u64", "USize": "usize"}
INT = re.compile(r"(0x[0-9A-Fa-f_]+|0b[01_]+|0o[0-7_]+|[0-9][0-9_]*)(?:_?([iu](?:8|16|32|64|size)))?$")


def expand(staple, stdlib, path):
    try:
        result = subprocess.run([staple, "expand", "--tree-dump", "--stdlib", stdlib, path], capture_output=True, timeout=120)
    except subprocess.TimeoutExpired:
        return "", "timeout"
    return result.stdout.decode(errors="replace"), result.stderr.decode(errors="replace")


def dumped_value(dump, name):
    """The folded value of `const name` in a tree dump, written compactly:
    literals, names and operators in order."""
    for match in re.finditer(r"kind: Const,.*?name: \"" + re.escape(name) + r"\",.*?value: Some\(", dump, re.S):
        start = match.end()
        depth = 1
        index = start
        while depth and index < len(dump):
            if dump[index] in "([{":
                depth += 1
            elif dump[index] in ")]}":
                depth -= 1
            index += 1
        body = dump[start:index - 1]
        parts = []
        for part in re.finditer(r'(?:literal|name): "((?:[^"\\]|\\.)*)"|operator: (\w+)|(Product)\(|(TypeAscription)\(', body):
            if part.group(1) is not None:
                parts.append(part.group(1).replace('\\"', '"'))
            elif part.group(2):
                parts.append({"Subtract": "-", "Add": "+", "Multiply": "*", "Divide": "/"}.get(part.group(2), part.group(2)))
            elif part.group(3):
                parts.append("(")
            else:
                parts.append("::")
        return " ".join(parts)
    return None


def literal_value(text):
    match = INT.match(text)
    if not match:
        return None
    digits = match.group(1).replace("_", "")
    value = int(digits, 0)
    return value, match.group(2)


def arithmetic(text, ty):
    """Evaluates `a op b op c` over integer literals (with optional leading `-`)
    left to right with * before + and -. Returns (value, every step fits) or None."""
    toks = re.findall(r"0x[0-9A-Fa-f_]+(?:_?[iu](?:8|16|32|64|size))?|0b[01_]+(?:_?[iu](?:8|16|32|64|size))?|0o[0-7_]+(?:_?[iu](?:8|16|32|64|size))?|[0-9][0-9_]*(?:_?[iu](?:8|16|32|64|size))?|[-+*()]|\S+", text)
    if any(t not in "+-*()" and literal_value(t) is None for t in toks) or "(" in toks:
        return None
    suffixes = {literal_value(t)[1] for t in toks if t not in "+-*" and literal_value(t)[1]}
    if len(suffixes) > 1:
        return None
    width = ty or (suffixes.pop() if suffixes else "i32")
    low, high = RANGES[width]
    fits = True

    def check(value):
        nonlocal fits
        if not low <= value <= high:
            fits = False
        return value

    position = 0

    def atom():
        nonlocal position
        if toks[position] == "-":
            position += 1
            return check(-atom())
        value = literal_value(toks[position])[0]
        position += 1
        return check(value)

    def term():
        nonlocal position
        value = atom()
        while position < len(toks) and toks[position] == "*":
            position += 1
            value = check(value * atom())
        return value

    value = term()
    while position < len(toks) and toks[position] in "+-":
        operator = toks[position]
        position += 1
        right = term()
        value = check(value + right if operator == "+" else value - right)
    if position != len(toks):
        return None
    return value, fits, width


def main():
    staple, stdlib, records_path, paths_path, out = sys.argv[1:6]
    records = [json.loads(line) for line in open(records_path)]
    paths = dict(line.rstrip("\n").split("\t", 1) for line in open(paths_path) if line.strip())
    inputs = sorted({record["input"] for record in records})
    with ThreadPoolExecutor(8) as pool:
        expanded = dict(zip(inputs, pool.map(lambda name: expand(staple, stdlib, paths[name]), inputs)))
    with open(out, "w") as handle:
        for record in records:
            stdout, stderr = expanded[record["input"]]
            folded = dumped_value(stdout, record["name"])
            at_line = [line for line in stderr.splitlines() if f"at line {record['line']}," in line]
            record["folded"] = folded
            record["status"] = "fails" if at_line or stderr == "timeout" or folded is None else "folds"
            if folded is None and not at_line and stderr != "timeout":
                at_line = [stderr.strip().splitlines()[0]] if stderr.strip() else ["no folded value"]
            record["diagnostic"] = at_line[0] if at_line else (stderr if stderr == "timeout" else None)
            annotation = record["annotation"]
            # A negative folded integer prints as `0 - (n - 1) - 1`.
            folded_value = arithmetic(folded, "i64") if folded else None
            unsuffixed = folded is not None and not re.search(r"[iu](?:8|16|32|64|size)\b", folded)
            record["untyped"] = annotation is None and folded_value is not None and unsuffixed
            record["i32"] = None
            if record["untyped"]:
                low, high = RANGES["i32"]
                record["i32"] = low <= folded_value[0] <= high
            ty = TYPES.get(annotation) if annotation else None
            simple = arithmetic(record["initializer"], ty) if (annotation is None or ty) else None
            record["steps"] = None if simple is None else simple[1]
            handle.write(json.dumps(record) + "\n")


if __name__ == "__main__":
    main()
