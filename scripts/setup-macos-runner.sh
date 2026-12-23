#!/bin/bash
# Run once in the dedicated runner user's macOS login session.
set -euo pipefail
umask 077

if [[ $(uname -s) != Darwin || $EUID == 0 ]]; then
  echo "Run as the dedicated non-root macOS user." >&2
  exit 1
fi

for tool in gitea-runner xcodebuild xcrun node npm git rustup cargo lipo codesign; do
  command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 1; }
done
xcodebuild -version
xcrun --sdk macosx --show-sdk-path
node -e 'if (Number(process.versions.node.split(".")[0]) < 22) throw Error("Install Node.js 22 LTS or newer")'
for target in x86_64-apple-darwin aarch64-apple-darwin; do
  rustup target list --installed | grep -Fx "$target" >/dev/null || {
    echo "Missing target: rustup target add $target" >&2
    exit 1
  }
done

label=app.solodevhub.gitea-runner
work="$HOME/.sdh-gitea-runner"
agent="$HOME/Library/LaunchAgents/$label.plist"
if [[ -e $agent ]]; then
  echo "Already configured. Inspect with: launchctl print gui/$UID/$label"
  exit 0
fi

mkdir -p "$work" "$HOME/Library/LaunchAgents"
cd "$work"
runner=$(command -v gitea-runner)
if [[ ! -f .runner ]]; then
  echo "Use the SDH repository registration token at the interactive prompt."
  "$runner" register --name sdh-macos --labels sdh-macos:host
fi
chmod 600 .runner

tmp=$(mktemp "$work/agent.XXXXXX")
trap 'rm -f "$tmp"' EXIT
plutil -create xml1 "$tmp"
plutil -insert Label -string "$label" "$tmp"
plutil -insert ProgramArguments -json '[]' "$tmp"
plutil -insert ProgramArguments.0 -string "$runner" "$tmp"
plutil -insert ProgramArguments.1 -string daemon "$tmp"
plutil -insert WorkingDirectory -string "$work" "$tmp"
plutil -insert EnvironmentVariables -json '{}' "$tmp"
plutil -insert EnvironmentVariables.PATH -string "$PATH" "$tmp"
plutil -insert StandardOutPath -string "$work/runner.log" "$tmp"
plutil -insert StandardErrorPath -string "$work/runner.err" "$tmp"
plutil -insert RunAtLoad -bool YES "$tmp"
plutil -insert KeepAlive -bool YES "$tmp"
plutil -lint "$tmp"
mv "$tmp" "$agent"
launchctl bootstrap "gui/$UID" "$agent"
echo "Check sdh-macos in the repository's Actions > Runners."
