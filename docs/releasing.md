# Releasing (for maintainers)

The extension downloads three small native programs, `java-lsp-proxy`, `intellij-lsp-proxy` and `gradle-lsp-bridge`, from this repository's GitHub releases. The release tag must match the extension version **exactly**, with a `v` in front: version `6.8.31-intellij.1` needs the tag `v6.8.31-intellij.1`.

Without a matching release the extension does not work for anyone who has no `lsp_proxy_path` set: JDTLS starts through `java-lsp-proxy`, the IntelliJ server through `intellij-lsp-proxy`, and Gradle build files need `gradle-lsp-bridge`. So publish the release right after every version change.

## One-time setup

GitHub disables workflows in forks. Open the **Actions** tab of the repository once and enable them.

## Making a release

1. **Set the version** in both files, to the same value:
   - `Cargo.toml` → `[workspace.package]` → `version`
   - `extension.toml` → `version`

   Then update the lockfile:

   ```sh
   cargo check
   ```

2. **Run the tests**:

   ```sh
   cargo test --workspace
   ```

3. **Commit and push** to `main`.

4. **Create the release** on GitHub, or with the GitHub CLI:

   ```sh
   gh release create v6.8.31-intellij.1 --title "v6.8.31-intellij.1" --notes "What changed"
   ```

   Publishing the release starts the `Release Binaries` workflow. It builds the three programs for macOS, Linux and Windows (Intel and ARM) and attaches them to the release. This takes a few minutes.

5. **Check** that the release now has 18 files attached (`java-lsp-proxy-*`, `intellij-lsp-proxy-*` and `gradle-lsp-bridge-*`).

6. **Check** that the workflow committed `release-checksums.json` to `main` ("Record checksums for v…"). The extension only runs a downloaded program whose SHA-256 is listed in that file for its own version. Until this commit is on `main`, the new version cannot start its language servers.

Users get the new binaries the next time Zed starts the language server with the new extension version.

### If the checksums commit is missing

The `Record checksums` job pushes to `main` with the workflow's token. If `main` is protected against such pushes, or the job failed, create the file yourself and commit it:

```sh
gh release download v6.8.31-intellij.1 --dir /tmp/release-assets --pattern 'java-lsp-proxy-*' --pattern 'intellij-lsp-proxy-*' --pattern 'gradle-lsp-bridge-*'
scripts/release-checksums.sh v6.8.31-intellij.1 /tmp/release-assets > release-checksums.json
```

The hashes are of the programs inside the archives, not of the archives.

## Keeping up with upstream

```sh
git fetch upstream
git merge upstream/main
```

Keep this fork's version suffix (`-intellij.N`), the `GITHUB_REPO` in `src/native_binary.rs` and this fork's `release-checksums.json` when you resolve conflicts. Upstream bumps its version on every release. Take its number and add the suffix again, for example `6.8.32-intellij.1`.
