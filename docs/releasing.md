# Releasing

Pushing a tag `vX.Y.Z` runs `.github/workflows/release.yml`, which builds and publishes the release.

## Cutting a release

1. On a branch, set `version` in `Cargo.toml` to `X.Y.Z` and run `cargo check` to update
   `Cargo.lock`.
2. Open a PR titled `chore: release X.Y.Z` and merge it.
3. Tag the merge commit on `main` and push the tag:

   ```sh
   git switch main && git pull --ff-only
   git tag -s vX.Y.Z -m vX.Y.Z
   git push origin vX.Y.Z
   ```

4. Watch the run with `gh run watch`.

## When the run fails

A failed run leaves no public release, at most a draft that the next run replaces. Fix the cause on
`main`, then move the tag to the fixed commit:

```sh
git push --delete origin vX.Y.Z
git tag -d vX.Y.Z
```

and tag again from step 3. Never move the tag of a published release: to ship a fix after one, bump
the version.
