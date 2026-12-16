#!/usr/bin/env bash
# (Re)create the pinned Python venv used by the parity harnesses.
#
# Installs the exact versions in tools/parity/python-requirements.txt plus an
# editable install of the Python Textual checkout, removes anything else, and
# prints the resulting package list. Idempotent: re-running converges the venv
# to the pins (it is only recreated when missing or on the wrong Python).
#
# Usage:
#   tools/parity/setup-python-venv.sh
#
# Environment overrides:
#   TEXTUAL_VENV      venv path            (default: /tmp/textual-venv)
#   TEXTUAL_CHECKOUT  Python Textual repo  (default: <main checkout>/../textual)
#   TEXTUAL_PYTHON    Python version       (default: 3.13)
#
# Requires `uv` (https://docs.astral.sh/uv/).
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
requirements="$here/python-requirements.txt"

venv="${TEXTUAL_VENV:-/tmp/textual-venv}"
python_version="${TEXTUAL_PYTHON:-3.13}"

if [[ -z "${TEXTUAL_CHECKOUT:-}" ]]; then
    # Resolve relative to the main checkout so this also works from a git
    # worktree (whose own parent directory is not the repo's parent).
    common_dir="$(git -C "$here" rev-parse --path-format=absolute --git-common-dir)"
    TEXTUAL_CHECKOUT="$(cd "$common_dir/../.." && pwd)/textual"
fi
checkout="$TEXTUAL_CHECKOUT"

command -v uv >/dev/null || { echo "error: uv not found on PATH" >&2; exit 1; }
[[ -f "$checkout/pyproject.toml" && -d "$checkout/src/textual" ]] || {
    echo "error: Python Textual checkout not found at $checkout (set TEXTUAL_CHECKOUT)" >&2
    exit 1
}

# Recreate only if missing or on a different Python minor version.
current=""
if [[ -x "$venv/bin/python" ]]; then
    current="$("$venv/bin/python" -c 'import sys; print("%d.%d" % sys.version_info[:2])' 2>/dev/null || true)"
fi
if [[ "$current" != "$python_version" ]]; then
    echo "==> creating venv $venv (Python $python_version)"
    uv venv --clear --python "$python_version" "$venv"
else
    echo "==> reusing venv $venv (Python $current)"
fi

# `uv pip sync` installs exactly this set and uninstalls anything else.
spec="$(mktemp)"
trap 'rm -f "$spec"' EXIT
grep -v '^\s*#' "$requirements" | grep -v '^\s*$' > "$spec"
echo "-e $checkout" >> "$spec"

echo "==> syncing pinned packages from $requirements"
VIRTUAL_ENV="$venv" uv pip sync --python "$venv/bin/python" "$spec"

echo "==> installed in $venv:"
VIRTUAL_ENV="$venv" uv pip list --python "$venv/bin/python"
"$venv/bin/python" -I -c 'import sys; print("python", sys.version.split()[0])'
