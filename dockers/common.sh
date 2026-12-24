#!/bin/bash
# common.sh — Sourced by the example scripts: finds chvm and how to become root

CHVM="$(command -v chvm)" || {
    echo "chvm not found in PATH. Install it first: make install" >&2
    exit 1
}

if [ "$(id -u)" -eq 0 ]; then
    SUDO=""
elif command -v doas >/dev/null 2>&1; then
    SUDO="doas"
elif command -v sudo >/dev/null 2>&1; then
    SUDO="sudo"
else
    echo "Running VMs needs root, and neither doas nor sudo is installed." >&2
    exit 1
fi

# Run chvm as root.
chvm() {
    ${SUDO:+"$SUDO"} "$CHVM" "$@"
}
