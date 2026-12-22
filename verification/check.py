#!/usr/bin/env python3
"""Check akon's TLA+ models with TLC.

For every model this runs the configuration of the code, which must pass, and
every configuration in tla/broken/ that belongs to it, which must fail on the
property that its first line names.

TLC is downloaded once and its checksum is checked. Set TLA2TOOLS to use your
own tla2tools.jar. Needs Java 11 or later and Python 3.9 or later.
"""

import argparse
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
TLA = HERE / "tla"
TLC_VERSION = "1.7.4"
TLC_URL = (
    "https://github.com/tlaplus/tlaplus/releases/download/"
    f"v{TLC_VERSION}/tla2tools.jar"
)
TLC_SHA256 = "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"


def tlc_jar() -> Path:
    if own := os.environ.get("TLA2TOOLS"):
        return Path(own)
    cache = Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache"))
    jar = cache / "akon-verification" / f"tla2tools-{TLC_VERSION}.jar"
    if not jar.exists():
        jar.parent.mkdir(parents=True, exist_ok=True)
        partial = jar.with_suffix(".partial")
        print(f"downloading TLC {TLC_VERSION}")
        urllib.request.urlretrieve(TLC_URL, partial)
        partial.rename(jar)
    digest = hashlib.sha256(jar.read_bytes()).hexdigest()
    if digest != TLC_SHA256:
        sys.exit(f"{jar} has checksum {digest}, expected {TLC_SHA256}")
    return jar


def run(jar: Path, spec: Path, config: Path) -> str:
    with tempfile.TemporaryDirectory(prefix="akon-tlc-") as work:
        command = [
            "java", "-XX:+UseParallelGC", "-cp", str(jar), "tlc2.TLC",
            "-workers", "auto", "-metadir", work, "-config", str(config),
            str(spec),
        ]
        return subprocess.run(
            command, cwd=work, capture_output=True, text=True, check=False
        ).stdout


def verdict(output: str) -> str:
    """The property TLC found broken, "pass", or "error"."""
    if broken := re.search(r"Invariant (\w+) is violated", output):
        return broken[1]
    if "Temporal properties were violated" in output:
        return "temporal"
    return "pass" if "No error has been found" in output else "error"


def expected(config: Path) -> str:
    """The property a broken configuration names in its first line."""
    first = config.read_text().splitlines()[0]
    found = re.fullmatch(r"\\\* breaks: (\w+)", first)
    if not found:
        sys.exit(f"{config} must start with '\\* breaks: <property>'")
    return found[1]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("model", nargs="*", help="models to check, default all")
    parser.add_argument("-v", "--verbose", action="store_true",
                        help="print TLC's output for each unexpected result")
    args = parser.parse_args()
    if not shutil.which("java"):
        sys.exit("java is not on the PATH")

    jar = tlc_jar()
    wrong = 0
    for spec in sorted(TLA.glob("*.tla")):
        name = spec.stem
        if args.model and name not in args.model:
            continue
        runs = [(TLA / f"{name}.cfg", "pass")]
        runs += [(c, expected(c))
                 for c in sorted((TLA / "broken").glob(f"{name}-*.cfg"))]
        for config, want in runs:
            output = run(jar, spec, config)
            got = verdict(output)
            states = re.findall(r"(\d+) distinct states found", output)
            ok = got == want
            wrong += not ok
            print(f"{'ok  ' if ok else 'FAIL'} {config.stem}: {got}"
                  f"{'' if ok else f', expected {want}'}"
                  f" ({states[-1] if states else '?'} states)", flush=True)
            if not ok and args.verbose:
                print(output)
    return 1 if wrong else 0


if __name__ == "__main__":
    sys.exit(main())
