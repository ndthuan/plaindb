# plaindb

plaindb is a document database whose data is plain text files: every document is one JSON, YAML or Markdown file that you can read, edit and diff with ordinary tools. One binary serves the store on the command line and to AI agents over the Model Context Protocol, and with git on, every transaction is a commit that can be pushed to a remote as a backup.

## Highlights

- **Hand edits are safe.** plaindb notices a file changed by hand and never overwrites it: a write that would overwrite it fails with `version_conflict`.
- **Attached files.** Images, PDFs and other binary files sit beside their document as ordinary files, written in the same transaction and commit.
- **Transactions.** Several documents change together or not at all, with `--if-version` checks, and several processes share one store.
- **Crash safe.** A crash never leaves half a transaction, and the durability level sets what a power loss can lose.
- **Queries and indexes.** Filters, sorting, paging, field selection and counts per value, with field, unique and text indexes. `patch` takes a merge patch or JSON Patch operations.
- **History and backup in git.** With git on, every transaction is a commit: read a document as of any time, list its history, push the store to a remote after each commit and restore it with `git clone`.
- **Made for AI agents.** `plaindb mcp` serves the store over the Model Context Protocol, with read-only and drop switches.
- **It checks itself.** `plaindb doctor` lists every problem with the command that fixes it, and `plaindb validate` reads every document against its schema.

## How it fits together

People, scripts and AI agents work on the same directory. plaindb is the only part that writes through rules: it checks each write against the files on disk, writes it whole or not at all, and turns it into a git commit. A person with an editor can still change any file, and plaindb picks the change up on its next command.

```mermaid
flowchart LR
    editor["Person with an editor"]
    script["Scripts and cron jobs<br/>plaindb ... --json"]
    agent["AI agent<br/>plaindb mcp"]
    plaindb["plaindb"]
    store[("Store directory<br/>one file per document")]
    git[("git history")]
    remote[("Remote repository<br/>backup")]

    script --> plaindb
    agent --> plaindb
    plaindb -- "checked, whole writes" --> store
    editor -- "hand edits" --> store
    store -- "read on every command" --> plaindb
    plaindb -- "one commit per write" --> git
    git -- "push" --> remote
```

A write goes through these steps, with git on, and stops with an error at the first that fails:

```mermaid
sequenceDiagram
    participant C as Caller
    participant P as plaindb
    participant F as Files on disk
    participant G as git
    C->>P: insert, put, patch, delete or tx
    P->>P: take the store's write lock
    P->>F: look for hand edits
    Note over P,F: a file changed since it was read<br/>fails with version_conflict
    P->>P: check --if-version and the JSON Schema
    P->>F: append the transaction to the journal and flush it
    P->>F: replace the document files
    P->>G: commit
    P-->>C: result with the new versions
    P->>G: push to the remote, now or in the background
```

## Use cases

plaindb fits data that people want to read and change themselves, that a program or an agent also writes, and that is worth keeping a history of.

- **Memory and working data for AI agents.** An agent keeps notes, tasks, decisions or research in a store through `plaindb mcp`. A person reads and corrects the same Markdown files in any editor, `plaindb history` shows what the agent changed and when, and a bad change is undone from git. `--read-only` gives an agent the store without the power to change it, and a `tx_id` makes a retried write land once.
- **Notes and a knowledge base.** A Markdown collection is a folder of notes with YAML front matter that other Markdown tools open too. Images and PDFs sit beside their note as attached files, and a text index finds words with or without their accents.
- **Data for scripts and small tools.** A reading list, an inventory, the state of a cron job or the records of a small internal tool, written with `plaindb ... --json` from any language. There is no server to run and no port to open, transactions keep related documents consistent, and several processes can share the store.
- **Data reviewed like code.** Catalogs, settings or content kept in a git repository, where each change is a readable diff of one file per document, a JSON Schema refuses bad documents, and `get --at` reads any document as it was on a date.
- **A record that is backed up as it changes.** With push on, every write is a commit on a remote within seconds, and a lost machine is restored with `git clone`.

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
- [Use with an AI agent](docs/mcp.md): connecting Claude Code and other MCP clients, and the tools.
- [Store format](docs/store-format.md): the directory layout, the three document formats, ids and names, system fields and versions.
- [Guarantees](docs/guarantees.md): what plaindb promises, each promise backed by tests.
- [Durability](docs/durability.md): the durability levels, the journal and checkpoints, and recovery after a crash.
- [Backup and restore](docs/backup.md): git history, pushing to a remote, restoring with `git clone`, and keeping the repository small.
- [Troubleshooting](docs/troubleshooting.md): `plaindb doctor` and what each check means.
- [Performance](docs/performance.md): git history size, speed and memory, measured.

Bug reports are welcome; [CONTRIBUTING.md](CONTRIBUTING.md) says how, and [SECURITY.md](.github/SECURITY.md) how to report a vulnerability.

## Limits

plaindb fits less well when the data is large or written fast. By default every write flushes to disk and makes a commit, the store is read from its files, and the measurements in [Performance](docs/performance.md) stop at tens of thousands of documents. Queries filter, sort, count and group on one collection; there are no joins. For millions of documents or many writes per second, a database server is the better tool.

These are not in scope:

- Sync between machines. A store has one place where it is written; a remote is a backup, nothing is pulled or merged automatically, and two copies that both change are merged by a person with git.
- A network server. plaindb is a library and a command that runs where the files are; it opens no port.
- Authentication and access control. Whoever can read or write the directory can read or write the data, and the MCP server does not ask who is calling.

## Licence

MIT, see [LICENSE](LICENSE).
