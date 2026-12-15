# Temporary Unica build for #30

Run `make setup-unica` before the initial Devkit doctor on a clean checkout.
All setup targets also include this step. On a cache miss
[`setup-unica.sh`](../../../scripts/setup-unica.sh) fetches a pinned public
source commit, builds it with its own Devkit and verifies the local package
against SHA-256. Set `UNICA_REPOSITORY` to the absolute path of a Git clone
containing that commit to avoid the source download. The client and editor
resolve the same ignored file. Never add, commit or push the archive or dist.

For a new source revision, run `make package package=ui` in the clean Unica
checkout. Update the commit and SHA-256 in the script and the 12-character
digest prefix in both package manifests. Run `make setup-unica`, then
`make sync preview=1`, `make sync` and `make setup app=desktop`.

## Required before merging #30 into v1

1. Switch the client dependency and editor development dependency to the
   published `@docouno/unica` npm beta. Explicitly include the beta in the
   editor peer range.
2. Remove the Make prerequisite, setup script, this directory and the
   CI setup steps and temporary guidance from AGENTS.md, README.md and
   docs/development.md.
3. Run `make sync preview=1` and `make sync`. Verify the lockfile has no local
   Unica references. Run setup, checks, tests and builds for web and desktop
   from a clean checkout without a sibling Unica repository.
4. Exercise code copying, revision selection, nested activity, search,
   slash commands and selection formatting in the running client.
