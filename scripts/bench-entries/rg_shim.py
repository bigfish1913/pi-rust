#!/usr/bin/env python3
"""Minimal ripgrep-compatible shim for the offline opencode evaluation.

opencode's `glob`/`grep` tools invoke the external `rg` binary. In this offline
environment opencode tries to download ripgrep from GitHub (~2 min stall), so we
provide a small local shim matching the flags opencode actually passes:

  rg --no-config --files --glob=**/*.py --glob=!**/.git/** .
  rg --no-config -n -H --hidden -g ... PATTERN PATH

Only the flags observed in opencode's tool invocations are handled; everything
unknown is passed through to grep as a fallback.
"""
import fnmatch
import os
import sys
from pathlib import Path

def path_matches(rel: str, globs: list[str]) -> bool:
    if not globs:
        return True
    inc = [g for g in globs if not g.startswith("!")]
    exc = [g[1:] for g in globs if g.startswith("!")]
    def m(pat: str) -> bool:
        if fnmatch.fnmatch(rel, pat):
            return True
        if pat.startswith("**/"):
            return fnmatch.fnmatch(rel, pat[3:])
        if "/" not in pat:
            return fnmatch.fnmatch(os.path.basename(rel), pat)
        return False
    if inc and not any(m(g) for g in inc):
        return False
    if any(m(g) for g in exc):
        return False
    return True

def main(argv: list[str]) -> int:
    args = list(argv[1:])
    files_mode = False
    globs: list[str] = []
    paths: list[str] = []
    rest: list[str] = []
    i = 0
    while i < len(args):
        a = args[i]
        if a in ("--no-config", "--hidden", "--no-messages", "--color=never", "--no-heading"):
            i += 1
            continue
        if a == "--files":
            files_mode = True
            i += 1
            continue
        if a in ("--glob", "-g") and i + 1 < len(args):
            globs.append(args[i + 1])
            i += 2
            continue
        if a.startswith("--glob="):
            globs.append(a.split("=", 1)[1])
            i += 1
            continue
        if a in ("--iglob",):
            i += 2
            continue
        if a.startswith("-"):
            rest.append(a)
            i += 1
            continue
        paths.append(a)
        i += 1
    if not files_mode:
        # fall back to grep for content search (best effort)
        return os.execvp("grep", ["grep", "-r"] + rest + paths)
    roots = paths or ["."]
    out = []
    for root in roots:
        p = Path(root)
        if p.is_file():
            out.append(str(p))
            continue
        for dirpath, dirnames, filenames in os.walk(p):
            dirnames[:] = [d for d in dirnames if d not in (".git", "node_modules")]
            for fn in filenames:
                full = Path(dirpath) / fn
                rel = os.path.relpath(full, p)
                rel = rel.replace(os.sep, "/")
                if path_matches(rel, globs):
                    out.append(str(full).replace(os.sep, "/"))
    out.sort()
    sys.stdout.write("\n".join(out) + ("\n" if out else ""))
    return 0

if __name__ == "__main__":
    sys.exit(main(sys.argv))
