#!/bin/bash
# Run in the dedicated runner user's macOS login session.
set -euo pipefail
umask 077

if [[ $(uname -s) != Darwin || $EUID == 0 ]]; then
  echo "Run as the dedicated non-root macOS user." >&2
  exit 1
fi

label=app.solodevhub.gitea-runner
work="$HOME/.sdh-gitea-runner"
agent="$HOME/Library/LaunchAgents/$label.plist"
domain="gui/$UID"
case "${1:-}" in
  --prepare-git|--prepare|--install|'') ;;
  *) echo "Usage: bash $0 [--prepare-git|--prepare|--install]" >&2; exit 1 ;;
esac
if [[ -e "$agent" && "${1:-}" != --prepare* ]]; then
  if ! launchctl print "$domain/$label" >/dev/null 2>&1; then
    launchctl bootstrap "$domain" "$agent"
  fi
  echo "Existing service: launchctl print $domain/$label"
  exit 0
fi

for tool in xcodebuild xcrun git lipo codesign plutil curl shasum; do
  command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 1; }
done
launchctl print "$domain" >/dev/null
xcodebuild -version
xcrun --sdk macosx --show-sdk-path
df -h "$HOME"
mkdir -p "$work"
cd "$work"
stage=$(mktemp -d "$work/prepare.XXXXXX")
trap 'find "$stage" -depth -delete' EXIT

download() {
  curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 "$1" -o "$stage/$2"
  printf '%s  %s\n' "$3" "$stage/$2" | shasum -a 256 -c -
}

check_git() {
  local tree commit
  "$1" -C "$stage/test-repo" worktree list --porcelain -z >/dev/null || return 1
  tree=$("$1" -C "$stage/test-repo" mktree </dev/null) || return 1
  commit=$("$1" -C "$stage/test-repo" -c user.name=probe -c user.email=probe@example.com \
    commit-tree "$tree" -m probe </dev/null) || return 1
  "$1" -C "$stage/test-repo" merge-tree --write-tree "$commit" "$commit" >/dev/null
}

git init -q "$stage/test-repo"
if [[ -n "${1:-}" ]]; then
  [[ $(uname -m) == x86_64 ]] || { echo "Automatic install is for Intel Macs only." >&2; exit 1; }
  # Keep the VM user's existing Node, rustup, Cargo settings and shell profiles intact.
  export CARGO_HOME="$work/cargo" RUSTUP_HOME="$work/rustup"
  export PATH="$work/bin:$work/node/bin:$CARGO_HOME/bin:/usr/bin:/bin:/usr/sbin:/sbin"
  mkdir -p "$work/bin" "$work/node"
  # CI must run on the oldest supported Git: prefer the stock one (2.39.5 in
  # Xcode 16.1) and drop our link to a newer build left by an earlier setup.
  if check_git /usr/bin/git 2>/dev/null; then
    if [[ -L "$work/bin/git" ]]; then rm "$work/bin/git"; fi
    hash -r
  elif ! check_git git 2>/dev/null; then
    git --version
    prefix="$work/git-2.56.1"
    download 'https://www.kernel.org/pub/software/scm/git/git-2.56.1.tar.xz' git.tar.xz \
      f0b0bf89264b9bd2e1c640363e7529643989da76281600473c50745cd34a607f
    tar -xJf "$stage/git.tar.xz" -C "$stage"
    make -s -C "$stage/git-2.56.1" -j2 prefix="$prefix" NO_HOMEBREW=1 \
      NO_RUST=1 NO_TCLTK=1 NO_GETTEXT=1 NO_PERL=1 install
    check_git "$prefix/bin/git"
    ln -s "$prefix/bin/git" "$work/bin/git"
    hash -r
  fi
fi
git --version
check_git git
if [[ "${1:-}" == --prepare-git ]]; then exit 0; fi

if [[ -n "${1:-}" ]]; then
  if [[ ! -x "$work/bin/gitea-runner" ]]; then
    download 'https://gitea.com/gitea/runner/releases/download/v6.2.1/gitea-runner-6.2.1-darwin-amd64' gitea-runner \
      a1ee6b69f8aeb05cd17c5189a9a9f013d533e6526d50ce7d59e863b95b8ef007
    install -m 700 "$stage/gitea-runner" "$work/bin/gitea-runner"
  fi
  if [[ ! -x "$work/node/bin/npm" ]]; then
    download 'https://nodejs.org/dist/v22.24.0/node-v22.24.0-darwin-x64.tar.gz' node.tar.gz \
      c31d8e8e0312aa534472f9bbc08745cc00df11ec32038a29a52c34a486478741
    tar -xzf "$stage/node.tar.gz" -C "$work/node" --strip-components 1
  fi
  if [[ ! -x "$CARGO_HOME/bin/rustup" ]]; then
    download 'https://static.rust-lang.org/rustup/archive/1.29.4/x86_64-apple-darwin/rustup-init' rustup-init \
      f97e49b1b02ec47930267463c8f1167971e1cef8b664ef98eabb891cdd420d40
    chmod 700 "$stage/rustup-init"
    "$stage/rustup-init" -y --profile minimal --default-toolchain none --no-modify-path
  fi
  rustup toolchain install 1.94.1 --profile minimal --target x86_64-apple-darwin,aarch64-apple-darwin
  rustup default 1.94.1
fi

gitea-runner --version
node --version
npm --version
cargo --version
node -e 'if (Number(process.versions.node.split(".")[0]) < 22) throw Error("Install Node.js 22 LTS or newer")'
echo 'fn main() { println!("SDH Intel smoke OK"); }' > "$stage/probe.rs"
for target in x86_64-apple-darwin aarch64-apple-darwin; do
  rustc "$stage/probe.rs" --target "$target" -o "$stage/probe"
  case "$target" in
    x86_64-*) lipo "$stage/probe" -verify_arch x86_64; [[ $(uname -m) != x86_64 ]] || "$stage/probe" ;;
    aarch64-*) lipo "$stage/probe" -verify_arch arm64 ;;
  esac
  echo "Linked $target"
done
if [[ "${1:-}" == --prepare ]]; then exit 0; fi
mkdir -p "$HOME/Library/LaunchAgents"
runner=$(command -v gitea-runner)
if [[ ! -f .runner ]]; then
  read -r -p 'Gitea HTTPS server URL: ' server
  node -e 'const u=new URL(process.argv[1]); if(u.protocol!=="https:"||u.username||u.password||u.search||u.hash) process.exit(1)' "$server"
  read -rs -p 'SDH repository runner registration token: ' registration
  echo
  GITEA_RUNNER_REGISTRATION_TOKEN="$registration" "$runner" register --no-interactive \
    --instance "$server" --name sdh-macos --labels sdh-macos:host
  unset registration
fi
chmod 600 .runner

tmp="$stage/agent.plist"
plutil -create xml1 "$tmp"
plutil -insert Label -string "$label" "$tmp"
plutil -insert ProgramArguments -json '[]' "$tmp"
plutil -insert ProgramArguments.0 -string "$runner" "$tmp"
plutil -insert ProgramArguments.1 -string daemon "$tmp"
plutil -insert WorkingDirectory -string "$work" "$tmp"
plutil -insert EnvironmentVariables -json '{}' "$tmp"
plutil -insert EnvironmentVariables.PATH -string "$PATH" "$tmp"
plutil -insert EnvironmentVariables.CARGO_BUILD_JOBS -string 2 "$tmp"
if [[ "${1:-}" == --install ]]; then
  plutil -insert EnvironmentVariables.CARGO_HOME -string "$CARGO_HOME" "$tmp"
  plutil -insert EnvironmentVariables.RUSTUP_HOME -string "$RUSTUP_HOME" "$tmp"
fi
plutil -insert StandardOutPath -string "$work/runner.log" "$tmp"
plutil -insert StandardErrorPath -string "$work/runner.err" "$tmp"
plutil -insert RunAtLoad -bool YES "$tmp"
plutil -insert KeepAlive -bool YES "$tmp"
plutil -lint "$tmp"
mv "$tmp" "$agent"
launchctl bootstrap "$domain" "$agent"
echo "Check sdh-macos in the repository's Actions > Runners."
