#!/usr/bin/env python3
"""Test-hygiene gate (AIR: tests are Automatic, Independent, Repeatable).

A test that cannot fail is a green light for nothing. This guard lists the
test functions that, by construction, do not do their job:

- no-assert: the body holds no assertion signal (an assert/debug_assert/
  expect/expect_*/verify_*/check_* call, the ? operator, unwrap(),
  is_ok()/is_err(), should_panic, panic!) and the test is not declared a
  smoke test — its doc comment or body comments must say "print-only" or
  "smoke". A declared smoke test is honest about the one thing it proves;
  an undeclared one reads as coverage that does not exist.
- ignore-reason: a bare #[ignore] with no reason string.
- test-calls-test: a test function calling another test function of the
  same crate (each test stays runnable alone, in any order).
- env-unlocked: set_var/remove_var/set_current_dir with no shared lock in
  the body (lock_test_env, env_lock, *_lock, *_LOCK, .lock(),
  .read().await, .write().await, serial).

Heuristic, deliberately dumb like the other guards: comments and string
literals are masked for the code checks, a brace-matched block is what
"body" means, and a callee name that is also a non-test function of the
crate is not treated as a called test. Scans crates/**/*.rs under the root
(desktop/src-tauri is its own workspace and is not scanned).

Default is dry-run: findings are printed, the exit code is 0. --enforce
exits 1 on any finding. --root points the scan at another tree (the guard
self-tests use fixture trees).
"""

import argparse
import collections
import re
import sys
from pathlib import Path

DEFAULT_ROOT = Path(__file__).resolve().parent.parent
SCAN = "crates"

CHAR_RE = re.compile(r"'(\\.|[^\\'])'")
RAW_STR_RE = re.compile(r"(b?r)(#*)\"")
TEST_ATTR_RE = re.compile(r"^[ \t]*#\[(?:[\w:]+::)?test\b[^\]]*\][ \t]*$", re.M)
FN_SIG_RE = re.compile(
    r'\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?'
    r'(?:extern\s+"[^"]*"\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)'
)
FN_DEF_RE = re.compile(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)")
ASSERT_RE = re.compile(
    r"\bassert|debug_assert|\bexpect\b|\bexpect_\w+\s*\(|\bverify_\w+\s*\("
    r"|\bcheck_\w+\s*\(|should_panic|\?|\bunwrap\(\)|is_ok\(\)|is_err\(\)"
    r"|panic!|unreachable!"
)
SMOKE_RE = re.compile(r"print-only|smoke", re.I)
BARE_IGNORE_RE = re.compile(r"#\[ignore\s*\]")
ENV_MUT_RE = re.compile(r"\bset_var\(|\bremove_var\(|set_current_dir\(")
LOCK_RE = re.compile(
    r"\b\w*_lock\b|\b\w*_[Ll]ock\b|\b[A-Z][A-Z0-9_]*_LOCK\b|\block_test_env\b"
    r"|\benv_lock\b|\.lock\(\s*\)|\.read\(\s*\)\s*\.await|\.write\(\s*\)\s*\.await"
    r"|\bserial\b"
)
CALL_RE = re.compile(r"(?<![\w.])([a-z_][a-z0-9_]*)\s*(?:::\s*)?\(")


def mask(src: str, kill_strings: bool) -> str:
    """Blank out comments (and, optionally, string literals), keeping offsets."""
    out = list(src)
    i, n = 0, len(src)

    def blank(start: int, end: int) -> None:
        for k in range(start, min(end, n)):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth += 1
                    j += 2
                elif src.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif c in "br" and RAW_STR_RE.match(src, i) and (
            i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")
        ):
            m = RAW_STR_RE.match(src, i)
            close = '"' + m.group(2)
            j = src.find(close, m.end())
            j = n if j < 0 else j + len(close)
            if kill_strings:
                blank(i, j)
            i = j
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                if src[j] == "\\":
                    j += 1
                j += 1
            j = min(j, n - 1)
            if kill_strings:
                blank(i, j + 1)
            i = j + 1
        elif c == "'":
            m = CHAR_RE.match(src, i)
            if m:
                if kill_strings:
                    blank(i, m.end())
                i = m.end()
            else:
                i += 1
        else:
            i += 1
    return "".join(out)


def match_brace(text: str, open_idx: int) -> int:
    depth = 0
    for k in range(open_idx, len(text)):
        if text[k] == "{":
            depth += 1
        elif text[k] == "}":
            depth -= 1
            if depth == 0:
                return k
    return len(text) - 1


def find_body(code: str, pos: int):
    """(open, close) brace offsets of the fn body that follows pos."""
    i, depth = pos, 0
    while i < len(code):
        ch = code[i]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        elif ch == "{" and depth == 0:
            return i, match_brace(code, i)
        elif ch == ";" and depth == 0:
            return None
        i += 1
    return None


def line_start(text: str, pos: int) -> int:
    return text.rfind("\n", 0, pos) + 1


def doc_block(code: str, cluster_start: int) -> str:
    """The // lines directly above the attribute cluster (doc comments)."""
    start = cluster_start
    while start > 0:
        prev_start = line_start(code, start - 1)
        if code[prev_start:start].strip().startswith("//"):
            start = prev_start
        else:
            break
    return code[start:cluster_start]


def scan_file(path: Path, src: str, code: str):
    rel = path.as_posix()
    parts = Path(rel).parts
    crate = "/".join(parts[:2]) if parts[0] == "crates" else parts[0]
    for m in TEST_ATTR_RE.finditer(code):
        cluster_start = line_start(code, m.start())
        cluster_end = code.find("\n", m.end())
        cluster_end = len(code) if cluster_end < 0 else cluster_end
        while True:  # attributes stacked below the test attribute
            nxt_end = code.find("\n", cluster_end + 1)
            nxt_end = len(code) if nxt_end < 0 else nxt_end
            if code[cluster_end + 1:nxt_end].strip().startswith("#["):
                cluster_end = nxt_end
            else:
                break
        while True:  # attributes stacked above it
            prev_start = line_start(code, cluster_start - 1) if cluster_start else 0
            if cluster_start and code[prev_start:cluster_start].strip().startswith("#["):
                cluster_start = prev_start
            else:
                break
        attrs = code[cluster_start:cluster_end + 1]
        docs = doc_block(src, cluster_start)
        # The signature follows the whole cluster: an attribute stacked
        # below #[test] (#[ignore = ".."], #[cfg(..)]) must not hide the fn.
        sig = FN_SIG_RE.match(code, cluster_end + 1)
        if not sig:
            continue
        body = find_body(code, sig.end())
        if not body:
            continue
        bopen, bclose = body
        fn_kw = re.search(r"\bfn\s+" + re.escape(sig.group(1)) + r"\b", code[sig.start():])
        yield {
            "path": rel,
            "fn_line": code.count("\n", 0, sig.start() + fn_kw.start()) + 1,
            "line": code.count("\n", 0, sig.start()) + 1,
            "name": sig.group(1),
            "crate": crate,
            "attrs": attrs,
            "docs": docs,
            "body_code": code[bopen + 1:bclose],
            "body_raw": src[bopen + 1:bclose],
            "code": code,
        }


def scan_tree(root: Path):
    """(tests, findings) for every #[test] fn under root/SCAN."""
    tests = []
    for path in sorted((root / SCAN).rglob("*.rs")):
        if "target" in path.relative_to(root).parts:
            continue
        src = path.read_text(encoding="utf-8", errors="replace")
        if "#[test" not in src and "tokio::test" not in src:
            continue
        code = mask(src, True)
        tests.extend(scan_file(path.relative_to(root), src, code))
    test_names = collections.defaultdict(set)
    for t in tests:
        test_names[t["crate"]].add(t["name"])
    # A callee name that some non-test fn of the crate also answers to is a
    # production callee, not a called test (definitions are told apart by
    # their own line, so a name defined both ways stays unreported).
    test_lines = {(t["path"], t["fn_line"]) for t in tests}
    plain_fns = collections.defaultdict(set)
    seen = set()
    for t in tests:
        if t["path"] in seen:
            continue
        seen.add(t["path"])
        for m in FN_DEF_RE.finditer(t["code"]):
            if (t["path"], t["code"].count("\n", 0, m.start()) + 1) not in test_lines:
                plain_fns[t["crate"]].add(m.group(1))
    findings = []
    for t in tests:
        where = "{}:{} {}".format(t["path"], t["line"], t["name"])
        if not ASSERT_RE.search(t["body_code"]) and not SMOKE_RE.search(
            t["docs"] + t["body_raw"]
        ):
            findings.append(
                (where, "no-assert", "no assertion and not declared print-only/smoke")
            )
        if BARE_IGNORE_RE.search(t["attrs"]):
            findings.append((where, "ignore-reason", "#[ignore] carries no reason"))
        callees = set(CALL_RE.findall(t["body_code"]))
        for callee in sorted(
            (callees & test_names[t["crate"]]) - {t["name"]} - plain_fns[t["crate"]]
        ):
            findings.append((where, "test-calls-test", "calls the test " + callee + "()"))
        if ENV_MUT_RE.search(t["body_code"]) and not LOCK_RE.search(t["body_code"]):
            findings.append(
                (where, "env-unlocked",
                 "mutates the process environment without a shared lock")
            )
    return tests, findings


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=DEFAULT_ROOT)
    parser.add_argument(
        "--enforce",
        action="store_true",
        help="exit 1 on any finding (default: report only)",
    )
    args = parser.parse_args()
    root = args.root.resolve()
    # A missing scan root yields zero tests and zero findings: without this
    # check `--enforce` passed on a renamed `crates/` or a wrong `--root`
    # (the sibling guards fail on a missing root for the same reason).
    if not (root / SCAN).is_dir():
        print("test-hygiene: scan root {} not found under {}".format(SCAN, root))
        return 1
    tests, findings = scan_tree(root)
    for where, rule, detail in sorted(findings):
        print(where + ": " + rule + " — " + detail)
    counts = collections.Counter(rule for _, rule, _ in findings)
    summary = ", ".join("{} {}".format(counts[r], r) for r in sorted(counts))
    print(
        "test-hygiene: {} findings ({}) across {} test functions".format(
            len(findings), summary or "0 findings", len(tests)
        )
    )
    if args.enforce and not tests:
        print("test-hygiene: no test functions found; nothing was checked")
        return 1
    if args.enforce and findings:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
