# plaindb

plaindb is a document database for AI agents whose data is plain text files: every document is one JSON, YAML or Markdown file that you can read and diff with ordinary tools. Many agents, on one machine or reaching it over ssh from others, read and write one store through the Model Context Protocol or the command line. Each write is checked and atomic, and with git on it is a commit that names the agent that made it and can be pushed to a remote as a backup.

## Highlights

- **Made for many AI agents.** `plaindb mcp` serves the store over the Model Context Protocol, also over ssh from other machines, with read-only and drop switches. `--actor` names the agent in the history, and a `tx_id` makes a retried write land once.
- **Attached files.** Images, PDFs and other binary files sit beside their document as ordinary files, written in the same transaction and commit.
- **Transactions.** Several documents change together or not at all, with `--if-version` checks, and several processes share one store.
- **Crash safe.** A crash never leaves half a transaction, and the durability level sets what a power loss can lose.
- **Hand edits are safe.** plaindb notices a file changed by hand and never overwrites it: a write that would overwrite it fails with `version_conflict`.
- **Queries and indexes.** Filters, sorting, paging, field selection and counts per value, with field, unique and text indexes. `patch` takes a merge patch or JSON Patch operations.
- **History and backup in git.** With git on, every transaction is a commit: read a document as of any time, list its history, push the store to a remote after each commit and restore it with `git clone`.
- **It checks itself.** `plaindb doctor` lists every problem with the command that fixes it, and `plaindb validate` reads every document against its schema.

## How it fits together

The store lives in one directory on one machine. Every agent works on it through its own `plaindb` process: an agent on that machine starts `plaindb mcp` itself, and an agent on another machine starts it over ssh, so nothing is copied or synced between machines. The processes share the store through its write lock, each write is checked and written whole or not at all, and with git on each one becomes a commit. A person can still read any file, and edit one by hand when something needs fixing: plaindb notices the change and never overwrites it.

```mermaid
flowchart LR
    subgraph hostA["Machine A"]
        agentA1["Agent"]
        agentA2["Agent"]
    end
    subgraph hostB["Machine B"]
        agentB["Agent"]
    end
    subgraph storeHost["Store machine"]
        localAgent["Agent or script"]
        procs["plaindb processes<br/>one per agent, sharing a write lock"]
        store[("Store directory<br/>one file per document")]
        git[("git history<br/>one commit per write")]
    end
    remote[("Remote repository<br/>backup")]

    agentA1 -- "ssh: plaindb mcp" --> procs
    agentA2 -- "ssh: plaindb mcp" --> procs
    agentB -- "ssh: plaindb mcp" --> procs
    localAgent -- "plaindb mcp or the CLI" --> procs
    procs --> store
    procs --> git
    git -- "push" --> remote
```

A write goes through these steps, with git on, and stops with an error at the first that fails:

```mermaid
sequenceDiagram
    participant A as Agent
    participant P as plaindb
    participant F as Files on disk
    participant G as git
    A->>P: insert, put, patch, delete or tx
    P->>P: take the store's write lock
    P->>F: look for changes made since the last read
    Note over P,F: a document changed since the agent read it<br/>fails with version_conflict
    P->>P: check --if-version and the JSON Schema
    P->>F: append the transaction to the journal and flush it
    P->>F: replace the document files
    P->>G: commit, naming the actor
    P-->>A: result with the new versions
    P->>G: push to the remote, now or in the background
```

## Use cases

plaindb fits data that many agents write and read together, that people want to be able to read and check without a special tool, and that is worth keeping a history of.

- **Shared memory for a fleet of agents.** Agents on several machines keep notes, tasks, decisions, research and their working state in one store. `--if-version` stops two agents from overwriting each other's change, a `tx_id` makes a write retried after a dropped connection land once, and `--read-only` gives an agent the store without the power to change it.
- **A record of what each agent did.** With git on, every write is a commit that carries the actor's name and the transaction id. `plaindb history` lists who changed a document and when, `get --at` reads it as it was, and a bad change is undone from git.
- **Data that people check rather than write.** The documents are files a person can read, grep and diff when something looks wrong, and fix by hand in the rare case it is needed. A JSON Schema keeps agents from writing documents of the wrong shape.
- **Notes and knowledge with attachments.** A Markdown collection is a folder of notes with YAML front matter. Images and PDFs sit beside their note as attached files, and a text index finds words with or without their accents.
- **Data for scripts and small tools.** `plaindb ... --json` from any language, with no server to run and no port to open, and transactions that keep related documents consistent.
- **A store that is backed up as it changes.** With push on, every write reaches a remote within seconds, and a lost machine is restored with `git clone`.

## Install

Download the archive for your platform from the [releases page](https://github.com/ndthuan/plaindb/releases), check it against `SHA256SUMS` and put `plaindb` on your `PATH`, or build it from source with `cargo install --git https://github.com/ndthuan/plaindb plaindb`. [Install](docs/install.md) lists the platforms and every step. Windows is not supported yet.

## Quickstart

Every step needs only the `plaindb` binary and `git`. `init` creates the store in the directory that `PLAINDB_STORE` names, which does not have to exist yet.

```sh
export PLAINDB_STORE="$PWD/mystore"
plaindb init
plaindb db create demo
plaindb collection create demo notes --format md
plaindb insert demo notes n1 --data '{"title": "Hello", "body": "First note"}'
plaindb find demo notes --filter '{"title": "Hello"}'
plaindb git enable
git init --bare --initial-branch=main /tmp/plaindb-backup.git
plaindb git remote set /tmp/plaindb-backup.git
plaindb config set push on-commit
plaindb insert demo notes n2 --data '{"title": "Second", "body": "Another note"}'
plaindb push
plaindb history demo notes n1
```

The first note is the file `mystore/demo/notes/n1.md`. `git enable` commits the store as it is and every write after it makes a commit. With push set to `on-commit` each commit is pushed to the backup repository, and `plaindb push` sends anything still waiting. `plaindb init --git` makes a store that is under git from the start.

## Documentation

- [Install](docs/install.md): the release archives and their platforms, checking a download, building from source, and when `git` is needed.
- [Command line](docs/cli.md): choosing a store, the commands, filters, settings, the `--json` output, exit statuses, error codes, import and export.
- [Use with an AI agent](docs/mcp.md): connecting Claude Code and other MCP clients, also from another machine over ssh, naming each agent, and the tools.
- [Store format](docs/store-format.md): the directory layout, the three document formats, ids and names, system fields and versions.
- [Guarantees](docs/guarantees.md): what plaindb promises, each promise backed by tests.
- [Durability](docs/durability.md): the durability levels, the journal and checkpoints, and recovery after a crash.
- [Backup and restore](docs/backup.md): git history, pushing to a remote, restoring with `git clone`, and keeping the repository small.
- [Troubleshooting](docs/troubleshooting.md): `plaindb doctor` and what each check means.
- [Performance](docs/performance.md): git history size, speed and memory, measured.

Bug reports are welcome; [CONTRIBUTING.md](CONTRIBUTING.md) says how, and [SECURITY.md](.github/SECURITY.md) how to report a vulnerability.

## Limits

plaindb fits less well when the data is large or written fast. Writes from all agents take turns on one lock, by default every write flushes to disk and makes a commit, the store is read from its files, and the measurements in [Performance](docs/performance.md) stop at tens of thousands of documents. Queries filter, sort, count and group on one collection; there are no joins. For millions of documents or many writes per second, a database server is the better tool.

These are not in scope:

- Sync between machines. A store has one place where it is written, and agents elsewhere reach it over ssh; a remote is a backup, nothing is pulled or merged automatically, and two copies that both change are merged by a person with git.
- A network server. plaindb is a library and a command that runs where the files are; it opens no port, and ssh is the way in from another machine.
- Authentication and access control. Whoever can read or write the directory, or log in over ssh as a user who can, can read or write the data. The MCP server does not ask who is calling, and `--actor` is a name the caller gives, not a proof of who it is.

## Licence

MIT, see [LICENSE](LICENSE).
