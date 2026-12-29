# Releasing Warte

A release is a signed tag `v<version>` on main. You make it on your machine with
[cargo-release](https://github.com/crate-ci/cargo-release) and
[git-cliff](https://git-cliff.org); `.github/workflows/release.yml` builds the packages from it
into a draft release, and you publish that.

1. Write the user-facing release notes in `CHANGELOG.md` under `## <version> (<YYYY-MM-DD>)` before
   running `cargo release`. Use `git cliff --unreleased --tag v<version>` to review the raw commits
   since the last tag, then edit them for someone upgrading from the previous release:

   - Group related commits into one bullet per user-visible change under `### Highlights`,
     `### Improvements`, and `### Fixes`.
   - Drop fixes for bugs that were introduced and fixed in the same release cycle.
   - Omit CI, test, and internal changes unless they directly affect users (for example, a security
     fix or a new package format). Put internal notes under `### Internal` if you want them kept in
     `CHANGELOG.md`.
   - Write in plain user terms without function names, JSON-RPC methods, crate names, or protocol
     acronyms.

   `dist/build.nu prepare-release` keeps your `## <version>` section if it is already at the top of
   `CHANGELOG.md`; otherwise it inserts the raw `git-cliff` output as a draft.

2. On main, with a clean tree (commit your `CHANGELOG.md` notes first, or amend them before
   pushing), preview the release and then create the signed release commit and tag:

   ```sh
   cargo release 0.4.0
   cargo release 0.4.0 --execute
   ```

   This updates every crate version, adds the release with today's date to `dist/releases.json`,
   regenerates the tracked packaging files, and creates one signed commit (`Release 0.4.0`) and the
   signed tag `v0.4.0`. Nothing is pushed automatically.

3. Push main and the tag: `git push origin main v0.4.0`. The release workflow verifies that the tag
   is signed by a key in `.github/allowed_signers`, builds and tests the packages, and creates a
   draft GitHub release containing the packages, `SHA256SUMS`, and the release's `CHANGELOG.md`
   section (excluding `### Internal` and `### Packaging and CI`).

4. Once the tag is pushed, run `just release-checksum` to record the source tarball SHA-256 in
   `dist/releases.json` and update `dist/aur/warte/PKGBUILD`.

5. Once the draft release is built, run `just windows-checksum` to record the Windows zip SHA-256 in
   `dist/releases.json` and update the Scoop manifest (`bucket/warte.json`).

6. Review the draft release, publish it, and then commit and push the files updated in steps 4 and
   5. Once the Scoop manifest is on main, Windows users can install the release with
   `scoop bucket add warte https://github.com/felintusun/warte` and `scoop install warte`, or use
   the `-setup.exe` installer from the release page.

You can build the Windows installer from a Windows build in `target/release` with
`just package installer`. It runs Inno Setup under Wine in a podman container, from the `wine`
stage of `ci/Containerfile`, which it builds the first time.

The Windows binaries and installer are not yet Authenticode-signed, so SmartScreen warns on
download. When you add a signing certificate later, sign `warten.exe` and `wartend.exe` before
packaging, enable `SignedUninstaller=yes`, and configure `SignTool` in `dist/formats.ncl`.
