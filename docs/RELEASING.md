# Releasing

## What a tag and a prebuilt binary are

- A **tag** is a name pinned to one commit, such as `v0.2.0`. It marks
  "this exact code is version 0.2.0".
- Pushing a tag starts `.github/workflows/release.yml`. That workflow
  compiles torlnk on GitHub's machines for five systems: Linux x86/ARM,
  macOS Apple silicon/Intel, and Windows. These are the **prebuilt
  binaries**.
- The workflow attaches each binary, plus a `.sha256` checksum, to a
  GitHub Release page for that tag.
- Users download a binary and run it, with no Rust needed.
- `torlnk update` reads the newest release, downloads the matching
  binary, and checks it against its checksum.

## First publish (once)

The placeholder `OWNER` stands for your GitHub username in five files.
Replace it everywhere with one command, then check that nothing is left:

```sh
git grep -l OWNER -- Cargo.toml README.md packaging | xargs sed -i 's/OWNER/your-github-name/g'
git grep -n OWNER -- Cargo.toml README.md packaging   # prints nothing when done
```

Then:

1. Set the `# Maintainer:` line in both PKGBUILDs.
2. Commit, create the empty `torlink-rs` repo on GitHub, and push:

   ```sh
   git remote add origin git@github.com:your-github-name/torlink-rs.git
   git push -u origin main
   ```

3. Wait until CI is green, then cut `v0.1.0` as below.


Run these from a clean `main` where CI is green.

1. **Choose the version.** Follow semver:
   - patch (`0.1.1`) for fixes
   - minor (`0.2.0`) for new features
   - major (`1.0.0`) for breaking changes
2. **Bump** `version` in `Cargo.toml`, then run `cargo check` so
   `Cargo.lock` follows.
3. **Update `CHANGELOG.md`:**
   - Rename `## [Unreleased]` to `## [0.2.0]`.
   - Add an empty `## [Unreleased]` above it.
4. **Commit:**
   ```sh
   git commit -am "chore(release): 0.2.0"
   ```
5. **Tag and push.** The tag must equal `v` + the Cargo.toml version, or
   the workflow stops:
   ```sh
   git tag -a v0.2.0 -m "torlink-rs 0.2.0"
   git push origin main v0.2.0
   ```
6. **Watch the run** in the Actions tab. The release appears only after
   all five builds pass.
7. **Optional, crates.io:**
   ```sh
   cargo publish --dry-run && cargo publish
   ```
8. **AUR:** follow `packaging/aur/README.md`.

## When a release build fails

Nothing is published, because the publish job waits for every build.
Fix the problem on `main`, then move the tag to the fixed commit:

```sh
git tag -d v0.2.0
git push origin :v0.2.0
```

Then tag the fixed commit and push again.

Never move a tag after its release is published: users and the AUR
already pinned its checksums. Release a new patch version instead.
