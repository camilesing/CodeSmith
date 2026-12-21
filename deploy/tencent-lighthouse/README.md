# Tencent Lighthouse deploy

`scripts/tencent-lighthouse/bootstrap-ubuntu.sh` lays out the server side:

- `/opt/codesmith-workspace` is the runtime's working directory
  (`WorkingDirectory` in `codesmith-runtime.service`) and the bridge's
  `CODESMITH_WORKSPACE`; the bootstrap creates it with a `worktrees/`
  subdirectory.
- `/opt/codesmith-workspace/codesmith` is the source checkout — what a
  deploy updates and builds, and where `install-services.sh` and `doctor.sh`
  run from.
- `/opt/codesmith/bridge` is the Feishu bridge install.

Before deploying, the server should already have that layout plus
`/etc/codesmith/runtime.env`, `/etc/codesmith/feishu-bridge.env`, and the
`codesmith-runtime` / `codesmith-feishu-bridge` systemd services (the bridge
side is documented in
[integrations/feishu-bridge](../../integrations/feishu-bridge/README.md)).

An existing deployment under the earlier `/opt/whalebro` root migrates like
this: stop both services, `mv /opt/whalebro /opt/codesmith-workspace` (when
the target already exists, move only its `codesmith` checkout into it), set
`CODESMITH_WORKSPACE=/opt/codesmith-workspace` in
`/etc/codesmith/feishu-bridge.env`, re-run
`sudo bash scripts/tencent-lighthouse/install-services.sh` from the moved
checkout to reinstall `codesmith-runtime.service`, then restart both services.
Two things do not survive the move on their own: a session recorded with a
cwd under `/opt/whalebro` names a path that no longer exists, and a git
worktree registered under the old root needs `git worktree repair` (run in the
moved checkout) before it can be entered again.

## Safety Notes

- Do not store Feishu App Secret or DeepSeek API keys in the repo or in CI.
  They belong in `/etc/codesmith/*.env` on Lighthouse.
- Do not expose `127.0.0.1:7878` through EdgeOne, a security group, or a public
  reverse proxy.
- Deploy by hand, not on every `main` push: a deploy restarts the phone
  bridge while a turn is active.
