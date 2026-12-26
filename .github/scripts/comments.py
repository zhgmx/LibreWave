import io
import os
import re
import subprocess
import tokenize
from collections import Counter
from pathlib import Path


TOKEN = re.compile(
    r'r(?P<hash>#*)".*?"(?P=hash)'
    r'|"(?:[^"\\]|\\.)*"'
    r"|'(?:[^'\\\n]|\\.)'"
    r'|(?P<comment>//[^\n]*|/\*)'
    r'|(?P<doc>#!?\s*\[\s*doc\s*=)',
    re.DOTALL,
)
RUST_DELIMITER = re.compile(r"/\*|\*/")
BLOCK_END = re.compile(r"\*/")


def comment_tokens(source, rust):
    cursor = 0
    delimiters = RUST_DELIMITER if rust else BLOCK_END
    while match := TOKEN.search(source, cursor):
        cursor = match.end()
        if match.lastgroup not in ("comment", "doc"):
            continue
        if match[0] == "/*":
            depth = 1
            for delimiter in delimiters.finditer(source, cursor):
                depth += 1 if delimiter[0] == "/*" else -1
                if depth == 0:
                    cursor = delimiter.end()
                    break
            else:
                cursor = len(source)
        yield match.start(), source[match.start():cursor]


def precedes_unsafe(lines, line):
    while line < len(lines) and lines[line].lstrip().startswith("// "):
        line += 1
    if line >= len(lines) or not lines[line].strip():
        return False
    statement = lines[line].strip()
    if statement.endswith(("(", "=")) and line + 1 < len(lines):
        statement += lines[line + 1]
    return re.search(r"\bunsafe\s+(?:impl\b|fn\b|\{)", statement) is not None


def contract(lines, line, text):
    if text == "/// ```compile_fail":
        for index in range(line, len(lines)):
            content = lines[index]
            if not content.lstrip().startswith("///"):
                return False
            if content.strip() == "/// ```":
                return True
        return False
    if text not in ("/// # Errors", "/// # Panics", "/// # Safety"):
        return False
    attribute = False
    for index in range(line, len(lines)):
        content = lines[index]
        if attribute or content.lstrip().startswith("#["):
            attribute = not content.rstrip().endswith("]")
        elif not content.lstrip().startswith("///"):
            return re.search(r"\b(?:fn|trait)\s+\w+", content) is not None
    return False


def comments(path, source):
    if path.suffix == ".py":
        for token in tokenize.generate_tokens(io.StringIO(source).readline):
            if token.type == tokenize.COMMENT:
                yield token.start[0], token.string
        return

    rust = path.suffix == ".rs"
    lines = source.split("\n")
    previous = 0
    allowed = None
    line = 1
    offset = 0
    for start, text in comment_tokens(source, rust):
        line += source.count("\n", offset, start)
        offset = start
        prefix = source[source.rfind("\n", 0, offset) + 1:offset]
        if not rust or prefix.strip() or not text.startswith("//"):
            yield line, text
            continue
        kind = "///" if text.startswith("///") else "//"
        if previous + 1 != line or kind != allowed:
            allowed = None
            if kind == "///" and contract(lines, line, text):
                allowed = "///"
            elif re.match(r"// SAFETY: \S", text) and precedes_unsafe(lines, line):
                allowed = "//"
        previous = line
        if not allowed:
            yield line, text
        if text == "/// ```":
            allowed = None


def violations(base):
    patterns = ("*.rs", "*.c", "*.h", "*.py")
    changed = subprocess.check_output(
        ["git", "diff", "--no-renames", "--diff-filter=AM", "--name-only", "-z", base, "--", *patterns]
    )
    new = subprocess.check_output(
        ["git", "ls-files", "-oz", "--exclude-standard", "--", *patterns]
    )
    for name in sorted(set((changed + new).decode().split("\0"))):
        if not name:
            continue
        path = Path(name)
        if not path.is_file() or path.is_symlink():
            continue
        old = subprocess.run(["git", "show", f"{base}:{name}"], capture_output=True, text=True)
        existing = Counter(text for _, text in comments(path, old.stdout))
        for line, text in comments(path, path.read_text()):
            if existing[text]:
                existing[text] -= 1
            else:
                yield f"{name}:{line}: unexpected comment: {text.splitlines()[0]}"


if __name__ == "__main__":
    base = os.getenv("COMMENT_BASE") or "HEAD"
    if base == "0" * 40 or subprocess.run(
        ["git", "cat-file", "-e", base], stderr=subprocess.DEVNULL
    ).returncode:
        base = subprocess.check_output(
            ["git", "merge-base", "origin/main", "HEAD^"], text=True
        ).strip()
    errors = list(violations(base))
    if errors:
        raise SystemExit("\n".join(errors))
