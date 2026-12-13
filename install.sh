#!/bin/sh
# Builds rs-rip and makes it available as a command. Run it again to update.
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
