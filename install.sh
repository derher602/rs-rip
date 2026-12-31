#!/bin/sh
# Builds rs-rip, installs Hiro for it, and makes it available as a command. Run it again to update.
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
program=$project/rs-rip
command=$HOME/.local/bin/rs-rip

if [ -e "$command" ] || [ -L "$command" ]; then
    if [ "$(readlink "$command" || true)" != "$program" ]; then
        echo "$command already exists and belongs to something else. Nothing was installed." >&2
        exit 1
    fi
fi

cargo build --release --locked --manifest-path "$project/Cargo.toml" --target-dir "$project/target"

# Hiro, which signs in and downloads, in a Python environment of its own inside app/. A known
# version, so that an update can't change how downloads are named. Set HIRO_VERSION to another
# commit or tag to try another one.
hiro_version=${HIRO_VERSION:-2b5b9b1}
venv=$project/app/hiro
mkdir -p "$project/app"
if ! command -v python3 >/dev/null; then
    echo "Hiro needs Python 3.11 or newer. Install python3, then run this again." >&2
    exit 1
fi
if [ ! -x "$venv/bin/python" ]; then
    python3 -m venv "$venv"
fi
"$venv/bin/python" -m pip install --quiet --upgrade pip
"$venv/bin/python" -m pip install --quiet "git+https://github.com/SyngUp/Hiro.git@$hiro_version"
echo "Hiro: $("$venv/bin/hiro" --version)"
if ! command -v ffmpeg >/dev/null; then
    echo "ffmpeg is not installed. It is needed to check files for damage and to convert songs."
fi

# Beside app/, which is where the program looks for it. Renamed into place, so that a copy
# that is running keeps working.
cp "$project/target/release/rs-rip" "$program.new"
mv -f "$program.new" "$program"
mkdir -p "$HOME/.local/bin"
ln -sfn "$program" "$command"

echo "Installed $("$program" --version). Start it with: rs-rip"
case ":$PATH:" in
    *":$HOME/.local/bin:"*) ;;
    *) echo "Add $HOME/.local/bin to your PATH first, or run $program" ;;
esac
