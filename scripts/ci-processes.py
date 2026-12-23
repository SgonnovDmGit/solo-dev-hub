"""Linux diagnostic job only. Never log command lines or environment values."""

import os
import subprocess
import tempfile
import time
from collections import Counter
from pathlib import Path


def read(path):
    try:
        return Path(path).read_text().strip()
    except OSError:
        return "unavailable"


def sample(stage):
    zombies = Counter()
    live = threads = 0
    for stat in Path("/proc").glob("[0-9]*/stat"):
        data = read(stat)
        if ") " not in data:
            continue
        head, tail = data.rsplit(") ", 1)
        fields = tail.split()
        if fields[0] == "Z":
            zombies[head.partition("(")[2], fields[1]] += 1
        else:
            live += 1
            threads += int(fields[17])
    metrics = {}
    for key in ("pids.current", "pids.max", "pids.events", "memory.events"):
        metrics[key] = read("/sys/fs/cgroup/" + key).replace("\n", ",")
    print("SDH_PROC", stage, "pid1", read("/proc/1/comm"), "live", live,
          "threads", threads, "Z", sum(zombies.values()), "name/ppid",
          zombies.most_common(5), metrics, flush=True)


def run(stage, args):
    sample("before-" + stage)
    with subprocess.Popen(args) as child:
        while True:
            try:
                code = child.wait(timeout=45)
                break
            except subprocess.TimeoutExpired:
                sample(stage)
    sample("after-" + stage)
    if code:
        raise SystemExit(code)


def git_probe():
    # The observer waits for every direct child in this isolated local-only fixture.
    with tempfile.TemporaryDirectory() as root:
        def git(*args):
            subprocess.run(["git", *args], cwd=root, check=True, stdout=subprocess.DEVNULL)

        git("init", "-q")
        git("symbolic-ref", "HEAD", "refs/heads/dev")
        git("-c", "user.name=Test", "-c", "user.email=test@example.invalid",
            "commit", "-qm", "sample", "--allow-empty")
        git("init", "-q", "--bare", "remote.git")
        git("push", "-q", "remote.git", "HEAD:dev")
        sample("before-fetch")
        for _ in range(20):
            git("fetch", "-q", "remote.git", "dev")
        time.sleep(1)
        sample("after-fetch")


if __name__ == "__main__":
    if os.environ.get("TAURI_SIGNING_PRIVATE_KEY"):
        raise SystemExit("Diagnostic must be unsigned")
    sample("start")
    if os.environ.get("SDH_EXPECT_INIT") and read("/proc/1/comm") not in ("docker-init", "tini"):
        print("SDH_PROC no container init detected; using tini subreaper", flush=True)
        os.environ.pop("SDH_EXPECT_INIT")
        os.execlp("tini", "tini", "-s", "--", "python3", __file__)
    git_probe()
    run("tests", ["setpriv", "--bounding-set=-dac_override,-dac_read_search", "cargo",
                  "test", "--locked", "--manifest-path", "src-tauri/Cargo.toml", "--lib",
                  "--", "--include-ignored", "--skip", "db::migrations::tests::export_fresh_schema_db"])
    run("package", ["node", "node_modules/@tauri-apps/cli/tauri.js", "build", "--ci",
                    "--target", "x86_64-unknown-linux-gnu", "--bundles", "appimage,deb",
                    "--config", '{"bundle":{"createUpdaterArtifacts":false}}', "--", "--locked"])
