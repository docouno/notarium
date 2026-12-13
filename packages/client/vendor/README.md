# Temporary local Unica package

This directory holds an unmodified MIT package tarball built from `docouno/unica`
(`make package package=ui`) so the checkout stays self-contained under offline
Devkit builds and CI before the first public `@docouno/unica` registry release.

- Current artifact: `docouno-unica-0.1.0-dev.336d4957abfb.tgz` (SHA-256 prefix `336d4957abfb`)
- Refresh: rebuild with `make package package=ui` in the Unica checkout, copy the
  resulting tarball here, update the `file:` specifier in both
  `packages/client/package.json` and `packages/editor/package.json`,
  and re-run `make sync && make setup`.
- Removal condition: replace the `file:` dependency with a published `@docouno/unica`
  version once the first public release is cut, then delete this directory.
