#!/bin/sh
# Check the proofs, and check that the committed traces are the ones that the
# model prints now. With --update, write the traces instead of comparing them.
#
# The Lean binary comes from $LEAN, or from the PATH.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
fixture="$here/../../akon-core/tests/fixtures/ladder_traces.jsonl"
lean=${LEAN:-lean}
want=$(sed 's/.*:v//' "$here/lean-toolchain")

if ! version=$("$lean" --version); then
    echo "error: cannot run Lean as '$lean'; set LEAN to the binary" >&2
    exit 1
fi
case $version in
*"version $want,"*) ;;
*)
    echo "error: need Lean $want, found: $version" >&2
    exit 1
    ;;
esac

# Lean checks every proof before it runs `main`. A hole in a proof is a
# warning, so warnings are errors here.
traces=$(mktemp)
trap 'rm -f "$traces"' EXIT
if ! "$lean" -DwarningAsError=true --run "$here/Ladder.lean" >"$traces"; then
    cat "$traces" >&2
    echo "error: the proofs do not check" >&2
    exit 1
fi
echo "ok: the proofs check"

if [ "${1:-}" = "--update" ]; then
    cat "$traces" >"$fixture"
    echo "ok: wrote $(wc -l <"$fixture") traces"
elif cmp "$traces" "$fixture"; then
    echo "ok: the committed traces match the model"
else
    echo "error: the committed traces are stale; run $0 --update" >&2
    exit 1
fi
