#!/usr/bin/env bash
# Lint tracked shell scripts and Git hooks with shellcheck at warning severity.
# Also reject pipefail pipelines whose reader can exit before the writer finishes.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
cd "$root"

scripts=()
while IFS= read -r -d '' path; do
  scripts+=("$path")
done < <(git ls-files -z '*.sh' '.githooks/*')

if [ "${#scripts[@]}" -eq 0 ]; then
  echo 'check-shellcheck: no tracked shell scripts found' >&2
  exit 1
fi

# Under pipefail, grep -q, grep -m, head, and awk that exits before END can
# SIGPIPE the writer, so a match is reported as failure. Capture the writer,
# use a here-string, or grep without -q and redirect to /dev/null.
check_early_exit_readers() {
  local hits status=0
  local -a scan_files=()
  if ! command -v python3 >/dev/null 2>&1; then
    echo 'check-shellcheck: python3 is required to reject early-exit pipe readers' >&2
    return 1
  fi
  while IFS= read -r -d '' path; do
    scan_files+=("$path")
  done < <(git ls-files -z '*.sh' '.githooks/*' '.github/workflows/*.yml')

  hits="$(python3 - "${scan_files[@]}" <<'PY'

import sys


def awk_early_exit(prog: str) -> bool:
    s = prog
    while True:
        idx = 0
        found = -1
        while True:
            pos = s.find("END", idx)
            if pos < 0:
                break
            before = s[pos - 1] if pos else ""
            after = s[pos + 3 :].lstrip()
            if (pos == 0 or not (before.isalnum() or before == "_")) and after.startswith("{"):
                found = pos
                brace = s.find("{", pos)
                break
            idx = pos + 3
        if found < 0:
            break
        i = brace + 1
        depth = 1
        quote = ""
        while i < len(s) and depth:
            c = s[i]
            if quote:
                if c == quote:
                    quote = ""
            elif c in "'\"":
                quote = c
            elif c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
            i += 1
        s = s[:found] + s[i:]
    token = []
    i = 0
    while i < len(s):
        c = s[i]
        if c.isalnum() or c == "_":
            token.append(c)
        else:
            if "".join(token) == "exit":
                return True
            token = []
        i += 1
    return "".join(token) == "exit"


def skip_gap(text: str, i: int, newlines: bool) -> int:
    n = len(text)
    while i < n:
        if text[i] in " \t" or (newlines and text[i] == "\n"):
            i += 1
            continue
        if text[i] == "\\" and i + 1 < n and text[i + 1] == "\n":
            i += 2
            continue
        if text[i] == "#" and (i == 0 or text[i - 1] in " \t\n"):
            while i < n and text[i] != "\n":
                i += 1
            continue
        break
    return i


def read_token(text: str, i: int) -> tuple[str, int]:
    n = len(text)
    if i < n and text[i] in "'\"":
        quote = text[i]
        i += 1
        tok = []
        while i < n and text[i] != quote:
            tok.append(text[i])
            i += 1
        if i < n:
            i += 1
        return "".join(tok), i
    start = i
    while i < n and text[i] not in " \t\n|;&(){}":
        i += 1
    return text[start:i], i


def grep_early_exit(text: str, i: int) -> bool:
    n = len(text)
    arg_opts = {
        "-e", "--regexp", "-f", "--file", "-m", "--max-count",
        "-A", "--after-context", "-B", "--before-context", "-C", "--context",
        "-D", "--devices", "-d", "--directories", "--label",
    }
    while i < n:
        i = skip_gap(text, i, False)
        if i >= n or text[i] in ";&|)}":
            return False
        token, i = read_token(text, i)
        if token in ("--quiet", "--silent") or token in ("-m", "--max-count") or token.startswith("--max-count="):
            return True
        if token.startswith("--") and "=" in token:
            continue
        if token in arg_opts:
            i = skip_gap(text, i, False)
            if i < n and text[i] not in ";&|)}":
                _, i = read_token(text, i)
            if token in ("-m", "--max-count"):
                return True
            continue
        if token.startswith("-") and not token.startswith("--") and token != "-":
            takes_arg = ""
            for ch in token[1:]:
                if ch in "qm":
                    return True
                if ch in "efABCDd":
                    takes_arg = ch
                    break
            if takes_arg and token.endswith(takes_arg):
                i = skip_gap(text, i, False)
                if i < n and text[i] not in ";&|)}":
                    _, i = read_token(text, i)
            continue
        if token == "--" or not token.startswith("-"):
            return False
    return False


def read_word(text: str, i: int) -> tuple[str, int]:
    return read_token(text, i)


def awk_program(text: str, i: int) -> str:
    n = len(text)
    while i < n:
        i = skip_gap(text, i, False)
        if i >= n or text[i] in ";&|)}":
            return ""
        if text[i] == "-":
            word, i = read_word(text, i)
            if word in ("-F", "-v"):
                i = skip_gap(text, i, False)
                if i < n and text[i] not in ";&|)}":
                    _, i = read_token(text, i)
            continue
        if text[i] in "'\"":
            prog, _ = read_token(text, i)
            return prog
        return ""
    return ""


def fold_yaml_block(block: list[str]) -> str:
    raw_lines = [line[:-1] if line.endswith("\n") else line for line in block]
    content_indent = None
    for line in raw_lines:
        if line.strip():
            content_indent = len(line) - len(line.lstrip(" "))
            break
    if content_indent is None:
        return "".join(block)
    out: list[str] = []
    prev_empty = True
    prev_more = False
    for line in raw_lines:
        if line.strip() == "":
            out.append("\n")
            prev_empty = True
            prev_more = False
            continue
        indent = len(line) - len(line.lstrip(" "))
        text = line[content_indent:] if indent >= content_indent else line.lstrip(" ")
        more = indent > content_indent
        if out and not prev_empty and not prev_more and not more:
            out.append(" ")
        elif out and not prev_empty:
            out.append("\n")
        out.append(text)
        prev_empty = False
        prev_more = more
    return "".join(out) + "\n"


def workflow_shell_chunks(text: str) -> list[str]:
    lines = text.splitlines(keepends=True)
    chunks: list[str] = []
    i = 0
    n = len(lines)
    markers = {"|", "|-", "|+", ">", ">-", ">+"}
    while i < n:
        raw = lines[i]
        stripped = raw.lstrip(" ")
        indent = len(raw) - len(stripped)
        body = stripped[2:].lstrip(" ") if stripped.startswith("- ") else stripped
        if not body.startswith("run:"):
            i += 1
            continue
        rest = body[4:]
        marker = rest.split("#", 1)[0].strip()
        if marker in markers:
            i += 1
            block_start = i
            block: list[str] = []
            while i < n:
                cur = lines[i]
                if cur.strip() == "":
                    block.append(cur)
                    i += 1
                    continue
                cur_indent = len(cur) - len(cur.lstrip(" "))
                if cur_indent <= indent:
                    break
                block.append(cur)
                i += 1
            body = fold_yaml_block(block) if marker.startswith(">") else "".join(block)
            chunks.append("\n" * block_start + body)
            continue
        inline = rest.split(" #", 1)[0]
        chunks.append("\n" * i + inline)
        i += 1
    return chunks


def heredoc_delimiter(text: str, i: int) -> tuple[str, int] | None:
    n = len(text)
    if i > 0 and text[i - 1] == "<":
        return None
    if text.startswith("<<<", i) or not text.startswith("<<", i):
        return None
    i += 2
    if i < n and text[i] == "-":
        i += 1
    while i < n and text[i] in " \t":
        i += 1
    if i >= n:
        return None
    if text[i] in "'\"":
        quote = text[i]
        i += 1
        start = i
        while i < n and text[i] != quote:
            i += 1
        delim = text[start:i]
        if i < n:
            i += 1
        return delim, i
    start = i
    while i < n and (text[i].isalnum() or text[i] in "_"):
        i += 1
    if i == start:
        return None
    return text[start:i], i


def scan(path: str, text: str) -> list[str]:
    hits: list[str] = []
    i = 0
    n = len(text)
    line = 1
    stack = ["code"]
    pending_heredoc = ""

    def mode() -> str:
        return stack[-1]

    while i < n:
        c = text[i]
        if c == "\n":
            line += 1
            i += 1
            if pending_heredoc:
                while i < n:
                    line_start = i
                    while i < n and text[i] != "\n":
                        i += 1
                    body = text[line_start:i].lstrip("\t")
                    if i < n:
                        i += 1
                    line += 1
                    if body == pending_heredoc:
                        pending_heredoc = ""
                        break
            continue
        current = mode()
        if current == "squote":
            if c == "'":
                stack.pop()
            i += 1
            continue
        if current == "dquote":
            if c == "\\" and i + 1 < n:
                i += 2
                continue
            if c == '"':
                stack.pop()
                i += 1
                continue
            if c == "$" and i + 1 < n and text[i + 1] == "(":
                stack.append("code")
                i += 2
                continue
            i += 1
            continue
        # code
        if c == "#" and (i == 0 or text[i - 1] in " \t\n"):
            while i < n and text[i] != "\n":
                i += 1
            continue
        if c == "\\" and i + 1 < n:
            i += 2
            continue
        if c == "'":
            stack.append("squote")
            i += 1
            continue
        if c == '"':
            stack.append("dquote")
            i += 1
            continue
        if c == "$" and i + 1 < n and text[i + 1] == "(":
            stack.append("code")
            i += 2
            continue
        if c == ")" and len(stack) > 1:
            stack.pop()
            i += 1
            continue
        parsed = heredoc_delimiter(text, i)
        if parsed is not None:
            pending_heredoc, i = parsed
            continue
        if c == "|":
            if (i + 1 < n and text[i + 1] == "|") or (i > 0 and text[i - 1] == "|"):
                i += 1
                continue
            start_line = text[:i].count("\n") + 1
            i += 1
            if i < n and text[i] == "&":
                i += 1
            i = skip_gap(text, i, True)
            cmd, i = read_word(text, i)
            if cmd == "grep" and grep_early_exit(text, i):
                hits.append(
                    f"{path}:{start_line}: pipe into grep -q or grep -m can SIGPIPE under pipefail; "
                    "use a here-string or grep without -q >/dev/null"
                )
            elif cmd == "head":
                hits.append(
                    f"{path}:{start_line}: pipe into head can SIGPIPE under pipefail; "
                    "capture the writer or use grep -m1 on a file"
                )
            elif cmd == "awk" and awk_early_exit(awk_program(text, i)):
                hits.append(
                    f"{path}:{start_line}: pipe into awk that exits early can SIGPIPE under pipefail; "
                    "pass a here-string or read the file directly"
                )
            continue
        i += 1
    return hits


def main(argv: list[str]) -> int:
    hits: list[str] = []
    for path in argv[1:]:
        with open(path, encoding="utf-8", errors="replace") as fh:
            text = fh.read()
        if path.endswith((".yml", ".yaml")):
            for chunk in workflow_shell_chunks(text):
                hits.extend(scan(path, chunk))
        else:
            hits.extend(scan(path, text))
    if hits:
        sys.stdout.write("\n".join(hits) + "\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
PY
)" || status=$?
  if [ "$status" -ne 0 ]; then
    printf '%s\n' "$hits" >&2
    echo 'check-shellcheck: replace early-exit pipe readers so pipefail cannot turn SIGPIPE into a false failure' >&2
    return 1
  fi
}

check_early_exit_readers

if ! command -v shellcheck >/dev/null 2>&1; then
  if [ "${GITHUB_ACTIONS:-}" = true ] || [ "${JMODGUARD_REQUIRE_SHELLCHECK:-0}" = 1 ]; then
    echo 'check-shellcheck: shellcheck is required in CI (install with: apt-get install -y shellcheck)' >&2
    exit 2
  fi
  echo 'check-shellcheck: shellcheck not installed locally; skipping shell lint' >&2
  exit 0
fi

cpus="$(nproc 2>/dev/null || echo 1)"
if [[ ! "$cpus" =~ ^[1-9][0-9]*$ ]] || (( cpus <= 1 || ${#scripts[@]} <= 2 )); then
  shellcheck -S warning "${scripts[@]}"
  echo "check-shellcheck: ok (${#scripts[@]} scripts)"
  exit 0
fi

# Keep sourced script clusters together so cross-file SC2034/SC2154 checks match
# a single invocation, while linting independent clusters in parallel.
publish_group=()
ci_group=()
other_scripts=()
for path in "${scripts[@]}"; do
  case "$path" in
    scripts/publish-image.sh|scripts/publish-image-test.sh)
      publish_group+=("$path")
      ;;
    scripts/ci-*.sh)
      ci_group+=("$path")
      ;;
    *)
      other_scripts+=("$path")
      ;;
  esac
done

tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT
pids=()
logs=()
run_group() {
  local idx="${#pids[@]}"
  local log="$tmp_dir/group-${idx}.log"
  logs+=("$log")
  shellcheck -S warning "$@" >"$log" 2>&1 &
  pids+=("$!")
}

[ "${#publish_group[@]}" -eq 0 ] || run_group "${publish_group[@]}"
[ "${#ci_group[@]}" -eq 0 ] || run_group "${ci_group[@]}"
if [ "${#other_scripts[@]}" -gt 0 ]; then
  other_workers=$((cpus > 2 ? cpus - 2 : 1))
  chunk=$(( (${#other_scripts[@]} + other_workers - 1) / other_workers ))
  for (( start = 0; start < ${#other_scripts[@]}; start += chunk )); do
    run_group "${other_scripts[@]:start:chunk}"
  done
fi

rc=0
for (( i = 0; i < ${#pids[@]}; i++ )); do
  group_rc=0
  wait "${pids[$i]}" || group_rc=$?
  if [ -s "${logs[$i]}" ]; then
    cat "${logs[$i]}" >&2
  fi
  if [ "$group_rc" -ne 0 ]; then
    rc="$group_rc"
  fi
done
[ "$rc" -eq 0 ] || exit "$rc"
echo "check-shellcheck: ok (${#scripts[@]} scripts)"
