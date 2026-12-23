# AUR packages

The AUR name `torlink` belongs to the Node.js torlink, which also installs
`/usr/bin/torlnk`. This port therefore ships as two packages, and both conflict
with `torlink`:

| Package          | Builds from                              | For whom                    |
|------------------|------------------------------------------|-----------------------------|
| `torlink-rs`     | the `vX.Y.Z` tag's source tarball (cargo) | users who build from source |
| `torlink-rs-bin` | the release's prebuilt `torlnk-<target>` | users who want no Rust toolchain |

pacman owns `/usr/bin/torlnk` in both. `torlnk update` refuses to touch a
binary under `/usr/bin/`, so users update through their AUR helper
(`yay -Syu`, `paru`), and `pacman -R torlink-rs` removes it cleanly.

## First time

1. Replace `OWNER` in both PKGBUILDs (and the `# Maintainer:` line) with the
   real GitHub owner and your name.
2. Add an SSH public key to your account at <https://aur.archlinux.org>
   (My Account → SSH Public Key), and in `~/.ssh/config`:

   ```
   Host aur.archlinux.org
     IdentityFile ~/.ssh/aur
     User aur
   ```
3. Clone each (empty) AUR repo. Cloning a name that does not exist yet creates it on first push:

   ```sh
   git clone ssh://aur@aur.archlinux.org/torlink-rs.git
   git clone ssh://aur@aur.archlinux.org/torlink-rs-bin.git
   ```
4. Copy `PKGBUILD` into each and follow the release routine below.
   An AUR repo holds only `PKGBUILD` and `.SRCINFO` (no binaries, no tarballs).

## Every release

Only after the `vX.Y.Z` tag is pushed **and** the release workflow has
published its binaries (the `-bin` package downloads them):

```sh
cd torlink-rs                     # then the same in torlink-rs-bin
# 1. pkgver=X.Y.Z and pkgrel=1 in PKGBUILD
updpkgsums                        # downloads the sources, writes real sha256sums
makepkg --printsrcinfo > .SRCINFO
# 2. test in a clean chroot (devtools):
extra-x86_64-build                #   or: makepkg -si in an archlinux:latest container
namcap PKGBUILD *.pkg.tar.zst
git add PKGBUILD .SRCINFO
git commit -m "Update to X.Y.Z"
git push
```

Never leave `SKIP` in `sha256sums` when pushing: `updpkgsums` replaces it.
Copy the final PKGBUILDs back into this folder so the repo stays in step.

## Only `pkgrel`

Bump `pkgrel` (2, 3, …) and keep `pkgver` when the program did not change but
the package did: a PKGBUILD fix, a new dependency, or a rebuild. Regenerate
`.SRCINFO`, commit, push. The next new version resets `pkgrel=1`.

## Docker test (no devtools)

```sh
docker run --rm -it -v "$PWD":/pkg:ro archlinux:latest bash -c '
  pacman -Syu --noconfirm --needed base-devel namcap
  useradd -m b && echo "b ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/b
  cp -r /pkg /home/b/pkg && chown -R b: /home/b/pkg && cd /home/b/pkg
  sudo -u b makepkg -si --noconfirm && torlnk --version && torlnk update
  namcap PKGBUILD *.pkg.tar.zst; pacman -R --noconfirm "$(. ./PKGBUILD; echo $pkgname)"'
```

`torlnk update` must exit non-zero saying the binary is managed by a package
manager (while `Cargo.toml` still has the `OWNER` placeholder it says updates
are off instead; both leave the file alone).
