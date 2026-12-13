#!/usr/bin/env bash
# Give sandboxed git the user's identity. This script runs before the sandbox,
# so it can read the real git config; sandboxed commands get the session's
# private home instead, which starts without one. It prints nothing: anything
# printed here would go into the model's first message.
set -eu
home="$TINYHAND_SESSION_DIR/home"
mkdir -p "$home"
for key in user.name user.email; do
  value=$(git config --global "$key" 2>/dev/null || true)
  [ -z "$value" ] || git config --file "$home/.gitconfig" "$key" "$value"
done
