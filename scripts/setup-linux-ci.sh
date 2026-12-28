#!/bin/bash
# Only install into the disposable job container, never on the runner host.
set -euo pipefail
# Gitea's job container need not expose Docker's optional /.dockerenv marker.
[[ "${GITHUB_ACTIONS:-}" == true ]] || { echo "Expected an Actions job" >&2; exit 1; }
[[ "$(uname -m)" == x86_64 ]] || { echo "Expected x86_64" >&2; exit 1; }
[[ "$EUID" == 0 ]] || { echo "Expected root in the job container" >&2; exit 1; }
: "${GITHUB_PATH:?Missing Actions path file}"
. /etc/os-release
if [[ "${1:-}" == diagnostics ]]; then
  [[ "$ID:$VERSION_ID" == ubuntu:22.04 && -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ]]
  curl -fsSL --retry 3 https://nodejs.org/dist/v22.24.0/node-v22.24.0-linux-x64.tar.xz -o /tmp/node.tar.xz
  echo 'd97f6cf3dcda8aac8401ffc168b0e6b6debb387a10816752e40e4bc88de33fa2  /tmp/node.tar.xz' | sha256sum -c -
  tar -xJf /tmp/node.tar.xz --strip-components=1 -C /usr/local
  npm ci
  set -- build
fi
echo "Build environment: $ID $VERSION_ID, $(uname -m), node $(node --version)"
export DEBIAN_FRONTEND=noninteractive
case "${1:-}" in
  build)
    [[ "$ID:$VERSION_ID" == ubuntu:22.04 ]] || { echo "Expected Ubuntu 22.04" >&2; exit 1; }
    apt-get -o APT::Sandbox::User=root install -y --no-install-recommends build-essential file wget pkg-config \
      libssl-dev libxdo-dev libwebkit2gtk-4.1-dev libappindicator3-dev \
      librsvg2-dev patchelf libdbus-1-dev libfuse2 libglib2.0-bin \
      util-linux tini libcurl4-openssl-dev libexpat1-dev zlib1g-dev \
      xdg-utils desktop-file-utils libgtk-3-bin
    # GitHub answered 503 to Tauri's own downloader in four v1.26.7 builds, each
    # time after the full suite. Tauri skips a download already in its cache.
    # Such an outage can outlast half a minute: eight retries wait about four.
    tools="${XDG_CACHE_HOME:-$HOME/.cache}/tauri"
    mkdir -p "$tools"
    while read -r sum name url; do
      curl -fsSL --retry 8 --retry-all-errors "https://$url" -o "$tools/$name"
      echo "$sum  $tools/$name" | sha256sum -c -
      chmod +x "$tools/$name"
    done <<'TOOLS'
f30140a43a0a59e46db21bdefdf749b9e9f2c6946e92afabbacf98b8ae73fb4f AppRun-x86_64 github.com/tauri-apps/binary-releases/releases/download/apprun-old/AppRun-x86_64
e762bea85c8eb0d4b3508d46e5c1f037f717d0f9303ae3b4aafc8b04991fa1ef linuxdeploy-x86_64.AppImage github.com/tauri-apps/binary-releases/releases/download/linuxdeploy/linuxdeploy-x86_64.AppImage
7804c9eef13e59bf2783aad9882ef9db8f3f3f9e8d631874b1d348d550a3693f linuxdeploy-plugin-gtk.sh raw.githubusercontent.com/tauri-apps/linuxdeploy-plugin-gtk/dda522bce37387f1b853d9095713bfaa924c8423/linuxdeploy-plugin-gtk.sh
c107b49d84edbffc6ab226ed1007e0626a4f7aa2c3a36b7782bef62351d49e94 linuxdeploy-plugin-gstreamer.sh raw.githubusercontent.com/tauri-apps/linuxdeploy-plugin-gstreamer/2a2e67491c32995a3f279ad0ecbe77abd512b42a/linuxdeploy-plugin-gstreamer.sh
TOOLS
    # Tauri copies these by absolute path when creating the AppImage.
    for tool in /usr/bin/xdg-open /usr/bin/xdg-mime /usr/bin/tini; do
      [[ -x "$tool" ]] || { echo "Missing $tool" >&2; exit 1; }
    done
    # The full suite runs on the oldest Git that shared Sync supports (2.38):
    # Windows development machines already cover the newest one.
    curl -fsSL --retry 3 https://www.kernel.org/pub/software/scm/git/git-2.38.5.tar.xz -o /tmp/git.tar.xz
    echo 'f1b3d39684545a1954a3ab6e11972405c8eb2cf16ae069e96d0502d97843aea5  /tmp/git.tar.xz' | sha256sum -c -
    tar -xJf /tmp/git.tar.xz -C /tmp
    make -s -C /tmp/git-2.38.5 -j4 prefix=/usr/local NO_TCLTK=1 NO_GETTEXT=1 NO_PERL=1 install
    hash -r
    git --version | grep -Fx 'git version 2.38.5'
    git worktree list --porcelain -z >/dev/null
    git merge-tree --write-tree HEAD HEAD >/dev/null
    ;;
  assemble)
    [[ "$ID:$VERSION_CODENAME" == debian:bookworm ]] || { echo "Expected Debian bookworm" >&2; exit 1; }
    if ! command -v python3 >/dev/null; then
      apt-get -o APT::Sandbox::User=root update -qq
      apt-get -o APT::Sandbox::User=root install -y --no-install-recommends python3
    fi
    curl -fsSL --retry 3 https://github.com/cli/cli/releases/download/v2.108.0/gh_2.108.0_linux_amd64.tar.gz -o /tmp/gh.tar.gz
    echo '09e70fd99387e52be0194131aafbac111d3404970ccc0a936f77654bba5f691e  /tmp/gh.tar.gz' | sha256sum -c -
    tar -xzf /tmp/gh.tar.gz -C /usr/local --strip-components=1 gh_2.108.0_linux_amd64/bin/gh
    gh --version
    ;;
  *) echo 'Expected build or assemble' >&2; exit 1 ;;
esac
curl -fsSL --retry 3 https://static.rust-lang.org/rustup/archive/1.29.4/x86_64-unknown-linux-gnu/rustup-init -o /tmp/rustup-init
echo 'dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13  /tmp/rustup-init' | sha256sum -c -
chmod +x /tmp/rustup-init
/tmp/rustup-init -y --profile minimal --default-toolchain 1.94.1 --no-modify-path
echo "$HOME/.cargo/bin" >> "$GITHUB_PATH"
"$HOME/.cargo/bin/rustc" --version
