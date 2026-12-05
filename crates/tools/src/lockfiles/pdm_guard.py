"""The Count's PDM launcher: PDM without any way to build a package.

PDM reads a package's metadata by building it (a PEP 517 metadata hook in an
isolated environment) when it has only a source distribution, or is a path,
URL or VCS dependency whose metadata is not static, and no setting turns
that off for `pdm lock`. This launcher replaces every entry point that leads
to a build, or to running a script or hook, with one that stops the process
before anything runs, keeps plugins from loading, then starts PDM's own
`main`.

    python -I pdm_guard.py <pdm version> <pdm arguments...>

It is started with the project's interpreter, which PDM resolves against
(`PDM_PYTHON`). It then finds the interpreter PDM is installed under from the
`pdm` script on PATH and restarts itself there, isolated (`-I`: no current
directory, script directory or PYTHON* variables on the path).

Exit status 86: PDM would have built a package or run a script.
Exit status 87: this is not a PDM the guard covers (another version, or an
entry point it replaces is missing), so it does not run at all.
"""

import importlib
import importlib.metadata
import os
import shutil
import sys

REFUSED = 86
UNGUARDED = 87
STAGE = "--patchula-guarded"

# (module, class or None, attribute): every way the PDM this guard covers can
# start a build or run code that is not PDM's own.
GUARDED = [
    # The PEP 517 hook call itself, through which every build backend runs.
    ("pyproject_hooks._impl", "BuildBackendHookCaller", "_call_hook"),
    # PDM's isolated build environment, which every builder (wheel, sdist,
    # editable) starts from and which installs a backend's requirements.
    ("pdm.builders.base", "EnvBuilder", "__init__"),
    # Metadata by building, and a candidate's own build.
    ("pdm.models.candidates", "PreparedCandidate", "_get_metadata_from_build"),
    ("pdm.models.candidates", "PreparedCandidate", "build"),
    # Scripts, which `pre_lock` and `post_lock` hooks run.
    ("pdm.cli.commands.run", "TaskRunner", "run"),
    ("pdm.cli.commands.run", "TaskRunner", "_run_process"),
]

# Entry points replaced by nothing: PDM calls them on every start, and
# nothing they would load may run.
SILENCED = [
    # Installed plugins and the project's own plugin directory.
    ("pdm.core", "Core", "load_plugins"),
]


def stop(status, message):
    sys.stderr.write(f"patchula: {message}\n")
    sys.stderr.flush()
    # Not an exception: nothing in PDM can catch it and carry on.
    os._exit(status)


def restart(expected, args):
    """Start this file again under the interpreter PDM is installed in."""
    # PDM resolves the project against the interpreter that started the
    # guard, the one the run asked for.
    os.environ["PDM_PYTHON"] = sys.executable
    script = shutil.which("pdm")
    if script is None:
        stop(UNGUARDED, "no pdm on PATH")
    with open(script, "rb") as handle:
        first = handle.readline().decode("utf-8", "replace").strip()
        second = handle.readline().decode("utf-8", "replace").strip()
    interpreter = first[2:].strip() if first.startswith("#!") else ""
    # The installer's trampoline for an interpreter path too long for a
    # shebang: `#!/bin/sh` then `'''exec' "<python>" "$0" "$@"`.
    prefix, suffix = "'''exec' \"", '" "$0" "$@"'
    if interpreter == "/bin/sh" and second.startswith(prefix) and second.endswith(suffix):
        interpreter = second[len(prefix) : -len(suffix)]
    if not os.path.isabs(interpreter) or not os.path.isfile(interpreter):
        stop(UNGUARDED, "the pdm script names no interpreter the guard can use")
    here = os.path.abspath(__file__)
    os.execv(interpreter, [interpreter, "-I", here, STAGE, expected, *args])


def refuser(name):
    def refuse(*args, **kwargs):
        stop(REFUSED, f"PDM reached {name}, which builds a package or runs a script; refused")

    return refuse


def nothing(*args, **kwargs):
    return None


def owner_of(module_name, owner_name, attribute):
    try:
        module = importlib.import_module(module_name)
    except Exception as error:
        stop(UNGUARDED, f"cannot import {module_name}: {error}")
    owner = module if owner_name is None else getattr(module, owner_name, None)
    if owner is None or not hasattr(owner, attribute):
        name = module_name if owner_name is None else f"{module_name}.{owner_name}"
        stop(UNGUARDED, f"{name} has no {attribute}")
    return owner


def guard():
    originals = []
    for module_name, owner_name, attribute in GUARDED + SILENCED:
        owner = owner_of(module_name, owner_name, attribute)
        qualified = ".".join(filter(None, [module_name, owner_name, attribute]))
        original = getattr(owner, attribute)
        silenced = (module_name, owner_name, attribute) in SILENCED
        replacement = nothing if silenced else refuser(qualified)
        setattr(owner, attribute, replacement)
        originals.append((original, replacement))
    # A module imported along the way may hold its own reference to a
    # function from `from x import y`: replace every one of those too.
    for module in list(sys.modules.values()):
        namespace = getattr(module, "__dict__", None)
        if not isinstance(namespace, dict):
            continue
        for key, value in list(namespace.items()):
            for original, replacement in originals:
                if value is original:
                    namespace[key] = replacement


def main():
    if len(sys.argv) >= 3 and sys.argv[1] == STAGE:
        expected, args = sys.argv[2], sys.argv[3:]
    else:
        if len(sys.argv) < 2:
            stop(UNGUARDED, "usage: pdm_guard.py <pdm version> <arguments...>")
        restart(sys.argv[1], sys.argv[2:])
        return
    try:
        installed = importlib.metadata.version("pdm")
    except importlib.metadata.PackageNotFoundError:
        stop(UNGUARDED, "PDM is not installed under this interpreter")
    if installed != expected:
        stop(UNGUARDED, f"PDM {installed} is not the {expected} the guard covers")
    guard()
    from pdm.core import main as pdm

    sys.argv = ["pdm", *args]
    sys.exit(pdm())


if __name__ == "__main__":
    main()
