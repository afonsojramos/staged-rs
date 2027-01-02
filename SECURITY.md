# Security policy

## Supported versions

Security fixes ship on the latest release line of `staged-core` and `staged-cli`. Once `1.0.0` is released, the latest `1.x` minor release receives security updates.

| Crate | Supported versions |
| --- | --- |
| `staged-core` | Latest release |
| `staged-cli` / `staged-rs` | Latest release |

## Reporting a vulnerability

Report suspected vulnerabilities privately through GitHub Security Advisories:

https://github.com/afonsojramos/staged-rs/security/advisories/new

Do not open a public GitHub issue for unpatched security bugs.

Include:

- The affected crate or binary version (`staged --version`).
- The operating system, Git version, and Node.js version if relevant.
- Minimal reproduction steps or a failing test repository.
- The impact you observed (for example, arbitrary command execution, unexpected file loss, or config trust bypass).

## Security model and boundaries

- **Command execution**: `staged` splits static command strings into argv without invoking a shell and runs every internal Git command with `GIT_LITERAL_PATHSPECS=1` and `-c core.quotepath=false` (except `git check-ignore`, which uses `./`-prefixed paths).
- **Config files**: A config file inside a repository is trusted project code (just like `package.json` scripts or a `Makefile`). When `staged` falls back to a config above the repository root on Unix, it ignores files owned by another user (outside the current user, the repository owner, and root).
- **Embedding `staged-core`**: Embedders that accept untrusted diff ranges for `FileSelection::diff` should validate the ref string (for example, rejecting leading `-` flags or whitespace) before passing it to `staged-core`.
