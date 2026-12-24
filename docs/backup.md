# Backup and restore


Git is optional. With it on, every transaction becomes one commit, or in manual mode one commit gathers many transactions, and each commit carries the ids of the transactions it holds. `plaindb commit` commits every difference between the databases on disk and HEAD; a file committed with git outside a database, like `docs/note.md`, or under a hidden name, like `main/.gitkeep`, is left as it is, while the files of a dropped database are removed.

To back a store up:

1. Turn git on and set a remote with `plaindb git remote set <url>`. The remote is a plain git remote, so it can be a hosted repository or a bare repository on another disk.
2. Run `plaindb config set push on-commit`. After each commit the store pushes the branch, and the write waits at most 10 seconds for it. It never forces a push. A store whose remote has no URL starts no push and the write reports no push outcome.
3. A failed push never fails the write. The commit stays local, and the status reports the number of unpushed commits and the last error. After a failure the push after a write waits 30 seconds, doubling with each further failure up to one hour; a write in that window reports `deferred` and starts no git process. `plaindb push`, and the MCP push tool, ignore the wait, try a push that fails up to three times, and run until every commit is on the remote or nothing more gets through; a push that lands ends the wait.
4. A push refused because the remote holds commits the store lacks marks the remote as ahead and stops pushing until a person has merged the remote into the store's repository with git and run `plaindb push --reset-remote-ahead`.

Each git process runs in its own process group: when it outlives its limit the whole group is killed, and a child it left behind holding its output delays the store by at most 2 seconds.

The store commits to the branch HEAD points at and pushes the `"branch"` setting, so the two must agree. When HEAD is detached or on another branch, a push sends nothing and fails with `head_off_branch`, a push after a write reports `failed` and records why, the status carries a `head_off_branch` warning and `plaindb doctor` names the `git switch` that fixes it. `plaindb config set branch` on a store with a repository only accepts the checked-out branch: switch with git first.

The commits are made by plaindb itself through gix, which runs no commit hook and signs nothing. The push runs the user's own `git`, with its hooks and credential helpers.

Credentials are git's own: the push uses the user's ssh agent and credential helpers, and the store keeps none. A remote URL that carries a user name or a token, like `https://user:token@example.com/data.git`, is shown by the status and by `plaindb doctor` as `https://***@example.com/data.git`.

Every `git` the store runs, for pushing and for housekeeping, is started the same way: messages are never translated, no password or passphrase prompt is ever shown, and ssh runs with `BatchMode=yes` unless `core.sshCommand` or `GIT_SSH_COMMAND` is set, so a remote that needs a passphrase fails at once with an error instead of waiting. A rejected push is recognised from git's machine-readable output, not from its wording. The `git` binary is the `PLAINDB_GIT` environment variable if set, else `git` on `PATH`; `PLAINDB_GIT` must be an absolute path or a program name, and any other value counts as no git found. The status names the one in use. A `"git_binary"` key left in `_store.json` by an older version is ignored, reported by the status as a `git_binary_ignored` warning and by `plaindb doctor`, and dropped the next time a setting is written. With push on and no binary found, the status carries a `git_not_found` warning and each write reports that its push did not happen.

To restore, run `git clone <remote> <directory>` and open that directory as a store. A cloned store is data: plaindb takes no program path from it, and it checks that `remote` is a plain remote name and `branch` a plain branch name before either reaches git, refusing to open a store whose `_store.json` breaks that with `invalid_config`. Documents, their versions and their history are the same as in the original, because a version is the git blob hash of the file bytes and timestamps are document fields. A test restores a store of 200 transactions over JSON, YAML and Markdown collections this way and compares every file, version and history.

Nothing is pulled or merged automatically.

## A long backlog

A push of up to 200 waiting commits is one `git push`. When more are waiting, the store pushes them in steps, oldest first: each step moves the remote branch forward to a later commit of the store's own history, at most 200 commits further on, until it reaches HEAD. A step that landed stays on the remote whatever happens to the next one, so an interrupted push goes on from there. The status follows each step: `unpushed` goes down, `last_push_at` is the time of the last step that landed, and `last_push_error` is set while the latest attempt failed.

- `plaindb push` and a background push give each step 60 seconds. A step that takes longer is cut and tried again with a quarter of its commits, down to a single one. A step that cannot be made smaller gets one more try of 5 minutes if the remote still answers, and only then has the push failed. The step grows again once steps land quickly, and its size is remembered between pushes.
- A write in `on-commit` mode sends one step within its 10 seconds. If its own commit is not on the remote yet, its result says `deferred` when the step landed and `failed` when it did not. A step cut off by the limit makes the step of the next write smaller, without the wait after a failure, which starts only when a step that cannot be made smaller fails. To send a long backlog at once, run `plaindb push`.
- A step always ends at a commit that contains everything the remote branch holds, so it is a fast-forward. Commits that only a merge connects to the remote branch go in one step with that merge, whatever their number.
- After a step that was cut off or refused, and before a long backlog, the store asks the remote where its branch is and corrects its own `refs/remotes/<remote>/<branch>`. A push that was cut off here but landed there is therefore counted, and is not mistaken for a remote that is ahead.

The checks of a push hold for every step: a remote that gets ahead, or a HEAD that leaves the branch, stops the push where it is.

## Push modes

The `"push"` setting takes one of three values, set with `plaindb config set push <mode>` or `plaindb init --push <mode>`:

- `off`, the default: nothing is pushed until `plaindb push`.
- `on-commit`: the write waits for its push, as described above, and its result names the outcome: `ok`, `failed`, `remote_ahead`, `deferred` or `git_not_found`. `deferred` means the commit is still waiting although nothing failed now: the wait after a failure is running, another push is, or a step of a longer backlog landed.
- `background`: the write returns as soon as it is committed and starts a detached `plaindb` process that pushes. Its result says `scheduled`, which means the push has started, not that it worked: this mode gives up the per-write confirmation of `on-commit`, and the outcome shows up later in the status (`last_push_at`, `last_push_error`, `unpushed`, `next_push_at`) and in `plaindb doctor`. Only one background push runs at a time; one that finds another running leaves the work to it, and the running one pushes again when new commits arrived while it pushed. It follows the same rules as the push after a write in `on-commit` mode: the branch check and the same wait after a failure. No write waits for it, so it is not held to 10 seconds and sends a whole backlog. The status shows `push_running` while a push runs, and doctor's `git_push_stuck` warns when one step of it has run for 10 minutes or more. A program that uses the plaindb library directly, rather than the `plaindb` command, pushes in place in this mode, as with `on-commit`.

## Keeping the repository small

Every `"gc_every"` commits (default 200, `0` turns it off, set with `plaindb config set gc_every`) the store runs `git gc --auto` in its directory. Git packs the loose objects only when it holds more than its own threshold, so most runs do nothing. The run happens after the write lock is released and after any push, so it never delays a write by another process or a backup. Only one run is active at a time; a run that finds another one busy, including a `git gc` started by a person, leaves it alone and is reported as busy. A `gc.pid` file in `.git` counts as a run started by a person: the automatic run does not start git and tries again after the next write.

A failed run never fails a write. The status reports the time, outcome and error of the last run. Through the library, an explicit run packs everything now and reports the size of `.git` before and after.
