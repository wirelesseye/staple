#!/usr/bin/env python3
"""Drive `staple lsp` over stdio and time analyses and requests.

usage: lsp-profile.py STAPLE STDLIB FILE [FILE ...] [--edits N] [--requests N]

For each file: open it, then make N edits (toggle a trailing newline), each
followed by a semanticTokens/full request; the server handles messages in
order, so the response arrives once the edit's analysis is done. Then N hover
and N completion requests. Prints per-phase server times (STAPLE_LSP_PROFILE)
for the edits, and round-trip times.
"""
import json, os, subprocess, sys, threading, time, queue, statistics
from pathlib import Path
from collections import defaultdict

args = sys.argv[1:]
edits = 5
requests_n = 5
if "--edits" in args:
    i = args.index("--edits"); edits = int(args[i + 1]); del args[i:i + 2]
if "--requests" in args:
    i = args.index("--requests"); requests_n = int(args[i + 1]); del args[i:i + 2]
staple, stdlib, files = args[0], args[1], args[2:]

proc = subprocess.Popen([staple, "lsp", "--stdlib", stdlib], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE, env={**os.environ, "STAPLE_LSP_PROFILE": "1"})
messages = queue.Queue()
profile_lines = queue.Queue()


def read_stdout():
    out = proc.stdout
    while True:
        headers = {}
        while True:
            line = out.readline()
            if not line:
                return
            line = line.decode().strip()
            if not line:
                break
            key, value = line.split(":", 1)
            headers[key.lower()] = value.strip()
        body = out.read(int(headers["content-length"]))
        messages.put(json.loads(body))


def read_stderr():
    for line in proc.stderr:
        line = line.decode().rstrip()
        if line.startswith("PROFILE "):
            _, label, ms = line.split()
            profile_lines.put((label, float(ms)))
        else:
            print("stderr:", line, file=sys.stderr)


threading.Thread(target=read_stdout, daemon=True).start()
threading.Thread(target=read_stderr, daemon=True).start()
next_id = [0]


def send(message):
    body = json.dumps(message).encode()
    proc.stdin.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
    proc.stdin.flush()


def request(method, params):
    next_id[0] += 1
    rid = next_id[0]
    started = time.perf_counter()
    send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
    while True:
        message = messages.get(timeout=600)
        if message.get("id") == rid:
            return message, (time.perf_counter() - started) * 1000


def notify(method, params):
    send({"jsonrpc": "2.0", "method": method, "params": params})


def drain_profile():
    """The phases of every analysis since the last drain, one dict per analysis."""
    analyses, current = [], defaultdict(float)
    while True:
        try:
            label, ms = profile_lines.get(timeout=0.2)
        except queue.Empty:
            break
        if label == "end":
            if current:
                analyses.append(dict(current))
            current = defaultdict(float)
        else:
            current[label] += ms
    # Two `finish` calls per analysis: the second holds only `drop`.
    merged = []
    for entry in analyses:
        if set(entry) == {"drop"} and merged:
            merged[-1]["drop"] = entry["drop"]
        else:
            merged.append(entry)
    return merged


request("initialize", {"processId": None, "rootUri": None, "capabilities": {}})
notify("initialized", {})


def position_of(text, needle):
    offset = text.find(needle)
    if offset < 0:
        return None
    line = text.count("\n", 0, offset)
    column = offset - (text.rfind("\n", 0, offset) + 1)
    return {"line": line, "character": column}


ORDER = ["parse", "config", "load", "import_errors", "fallback_clone", "expand", "resolve", "rebase",
         "definitions_resolved", "clone_resolved", "check", "definitions", "hover", "completion", "between",
         "semantic", "keep_typed", "store", "publish", "drop"]

for file in files:
    path = Path(file).resolve()
    uri = path.as_uri()
    text = path.read_text()
    version = 1
    started = time.perf_counter()
    notify("textDocument/didOpen", {"textDocument": {"uri": uri, "languageId": "staple", "version": version,
                                                       "text": text}})
    _, open_ms = request("textDocument/semanticTokens/full", {"textDocument": {"uri": uri}})
    open_profile = drain_profile()
    edit_round_trips, edit_profiles = [], []
    for n in range(edits):
        version += 1
        current = text + ("\n" if n % 2 == 0 else "")
        started = time.perf_counter()
        notify("textDocument/didChange", {"textDocument": {"uri": uri, "version": version},
                                          "contentChanges": [{"text": current}]})
        _, ms = request("textDocument/semanticTokens/full", {"textDocument": {"uri": uri}})
        edit_round_trips.append(ms)
        edit_profiles.extend(drain_profile())
    # A request alone, for the round trip without an analysis.
    _, tokens_ms = request("textDocument/semanticTokens/full", {"textDocument": {"uri": uri}})
    hover_at = position_of(text, "println") or position_of(text, "def ") or {"line": 0, "character": 0}
    if "def " in text and not position_of(text, "println"):
        hover_at = dict(hover_at, character=hover_at["character"] + 4)
    hovers = [request("textDocument/hover", {"textDocument": {"uri": uri}, "position": hover_at})[1]
              for _ in range(requests_n)]
    completions = [request("textDocument/completion", {"textDocument": {"uri": uri}, "position": hover_at})[1]
                   for _ in range(requests_n)]

    print(f"== {file} ({text.count(chr(10))} lines)")
    print(f"open round trip {open_ms:.1f} ms; edit round trips best {min(edit_round_trips):.1f} "
          f"median {statistics.median(edit_round_trips):.1f} ms; tokens alone {tokens_ms:.1f} ms; "
          f"hover best {min(hovers):.1f} ms; completion best {min(completions):.1f} ms")
    if edit_profiles:
        totals = [sum(p.values()) - p.get("expand", 0) - p.get("fallback_clone", 0) for p in edit_profiles]
        best = edit_profiles[totals.index(min(totals))]
        labels = [label for label in ORDER if any(label in p for p in edit_profiles)]
        labels += sorted({l for p in edit_profiles for l in p} - set(labels))
        print("  phase (ms)          best-edit   median")
        for label in labels:
            values = [p.get(label, 0.0) for p in edit_profiles]
            print(f"  {label:20s} {best.get(label, 0.0):9.1f} {statistics.median(values):8.1f}")
        print(f"  {'total (analysis)':20s} {min(totals):9.1f} {statistics.median(totals):8.1f}"
              "   (expand and fallback_clone are inside resolve)")
    sys.stdout.flush()
    notify("textDocument/didClose", {"textDocument": {"uri": uri}})

request("shutdown", None)
notify("exit", None)
proc.wait(timeout=30)
