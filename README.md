# treesweep

Finds old git worktrees and generated folders, shows what deleting them would really free, and deletes the ones you tick.

Coding agents often create a worktree per task. Each one can hold gigabytes of builds, and they are easy to forget.

## Install

macOS and Linux only. It needs `git` 2.36 or later and `lsof`, which macOS already has.

**Ready-made program.** On a Mac with Apple silicon:

```bash
mkdir -p ~/.local/bin && curl -fsSL https://github.com/yesacarlosm/treesweep/releases/latest/download/treesweep-aarch64-apple-darwin.tar.gz | tar -xz -C ~/.local/bin treesweep
```

If your terminal then cannot find `treesweep`, add `~/.local/bin` to your `PATH`.

On other computers, change the file name in that command:

| Computer | File |
|---|---|
| Mac with Intel | `treesweep-x86_64-apple-darwin.tar.gz` |
| Linux, Intel or AMD | `treesweep-x86_64-unknown-linux-gnu.tar.gz` |
| Linux, ARM | `treesweep-aarch64-unknown-linux-gnu.tar.gz` |

**With Rust installed:**

```bash
cargo install --locked --git https://github.com/yesacarlosm/treesweep
```

To see pull request status, install the GitHub CLI (`gh`) and sign in.

## Set up

```bash
treesweep setup
```

It asks which folders hold your repositories. You can change them later:

```bash
treesweep config add ~/code
treesweep config remove ~/code
treesweep config show
```

Every worktree of a repository in those folders is found, wherever it is stored and whichever tool made it. The shared worktree folders of Codex, OpenCode and Cursor are also checked by default, mainly to find leftovers. If your tool keeps worktrees somewhere else, add that folder too. Settings are saved in `~/.config/treesweep/config.toml`.

## Use

| Command | What it does |
|---|---|
| `treesweep` | Lists everything, lets you tick what to delete, then asks you to confirm |
| `treesweep list` | Only lists; add `--json` for scripts |
| `treesweep rust` | Only Rust build folders |
| `treesweep rm NAME` | Deletes one worktree, by folder or branch name |

| Option | What it does |
|---|---|
| `--days N` | Age limit for worktrees, Rust builds and caches |
| `--node-days N` | Age limit for `node_modules` |
| `--offline` | Does not ask GitHub about pull requests |

## What it suggests

| What | Ticked when |
|---|---|
| Worktrees | 2 days without activity, no uncommitted or local-only files, and the pull request is merged |
| Rust `target` and Swift `.build`, also in projects outside git | 2 days without a build |
| `.next`, `.turbo`, `.vite`, `.parcel-cache`, `.svelte-kit` and Python caches | 2 days without a change |
| `node_modules` | 14 days without activity, and the project has a lockfile |
| `dist`, `build`, `out`, `coverage` and `.sst` | Never. They start with `CHECK FIRST`, because people also use some of these names for their own files, and `.sst` may hold deployment records |

You can tick anything else yourself. Those rows start with the reason they are not suggested, such as `2 UNCOMMITTED`, `LOCAL FILES`, `NOT MERGED` or `RECENT`, and the final confirmation lists them separately. The A key ticks everything, including those. Activity in a worktree means a commit, a file edit or a build.

Folders inside a worktree are listed under it, marked `└`. Deleting the worktree deletes them too.

## What it never deletes

- Main checkouts and branches.
- Worktrees that are open in a running program, locked, in the middle of a rebase or merge, or holding another checkout.
- Worktrees with commits that no branch, tag or remote has.
- Anything outside git, except leftover worktrees and Rust or Swift builds that carry the build tool's own signature.
- In repositories, generated folders that git does not ignore, that hold a tracked file, or that a build or dev server is using.

Uncommitted files need a second, typed confirmation. Every check runs again just before deleting, and a worktree or output folder that changed while the list was open is kept. Deleting always needs a terminal.

## Limits

- Deleted files do not go to the Trash.
- A second full `git clone` counts as its own repository, so it is never offered.
- Files git ignores, such as `.env`, are listed as "only here" when they differ from the main checkout. They are deleted with the worktree.
- Sizes are estimates. Copies shared between two items you delete together free more than shown.
- Caches and `node_modules` under 1 MB are not listed.

## License

MIT
