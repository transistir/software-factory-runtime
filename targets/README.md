# Targets

A target is one repository the factory works on. Everything the factory knows about it
lives in one folder here, so adding a repository means adding a folder, not changing
the factory. `deploy/setup-host.sh <name>` sets a target up on the factory host.

| File | What it is |
| --- | --- |
| `profile.toml` | The repository profile (spec part 18, schema in `profiles/repository-profile.schema.json`): base branch, install, prepare (files the target generates and does not commit) and test commands, proposed protected paths, systems that run code on a push or PR, CI steps that can turn red without a change (`[ci]`). Product facts only; the policy decides. |
| `factory-run.example.toml` | The run config for `factory run`, `confirm`, `merged` and `replay`: target and fork URLs, label, image name, toolchain files, and `[observed]` with the settings you checked by hand, including every workflow in the repository. Relative paths are relative to this folder. `setup-host.sh` copies it to `factory-run.toml` (ignored by git) with the host's paths. |
| `Dockerfile` | The warm image the worker and the verifier run in, built from a checkout of the target's base branch. It must let the profile's install command run offline. |
| `check.sh` | `check.sh <checkout> [image]`: ripgrep, then the offline install and `prepare` from the profile, then the whole test suite, in a container set up like the sandbox. The gate needs the suite to pass on the base. |

The target also needs a `[repos."<owner>/<name>"]` section and a build rule in
`policy/factory.toml`, because the policy is shared and decides for every repository.

## Adding a target

1. Copy `guia-la/` to `targets/<name>/` and rewrite each file for the new repository.
   List every workflow in `.github/workflows`, with its triggers and whether it runs
   code from a PR.
2. Add the repository to `policy/factory.toml`.
3. Check the image: `deploy/setup-host.sh <name>` builds it and runs `check.sh`.
4. The one-time steps on GitHub are the same for every target: a fork in an
   organisation you own with Actions off, the factory's GitHub App installed on the fork
   and on the target (or a fine-grained token for the fork, Contents read and write, and
   one for the target, Issues read, Pull requests read and write), then the two `factory confirm` commands and an owner's label on one small issue.
   `docs/walking-skeleton-guia-la.md` walks through them for guia-la.

## Limits today

- The verifier runs Vitest only (the walking skeleton's slice of the runner contract,
  M2-06), so a target must be a Node repository whose tests run under Vitest.
- `[observed]` is typed in by hand until the GitHub reader (M0-06) reads it.
