# Releasing (for maintainers)

The extension downloads two small native programs, `java-lsp-proxy` and `gradle-lsp-bridge`, from this repository's GitHub releases. The release tag must match the extension version **exactly**, with a `v` in front: version `6.8.31-intellij.1` needs the tag `v6.8.31-intellij.1`.

Without a matching release the extension does not work for anyone who has no `lsp_proxy_path` set: JDTLS and IntelliJ both start through `java-lsp-proxy`, and Gradle build files need `gradle-lsp-bridge`. So publish the release right after every version change.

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

   Publishing the release starts the `Release Binaries` workflow. It builds both programs for macOS, Linux and Windows (Intel and ARM) and attaches them to the release. This takes a few minutes.

5. **Check** that the release now has 12 files attached (`java-lsp-proxy-*` and `gradle-lsp-bridge-*`).

Users get the new binaries the next time Zed starts the language server with the new extension version.

## Keeping up with upstream

```sh
git fetch upstream
git merge upstream/main
```

Keep this fork's version suffix (`-intellij.N`) and the `GITHUB_REPO` in `src/native_binary.rs` when you resolve conflicts. Upstream bumps its version on every release. Take its number and add the suffix again, for example `6.8.32-intellij.1`.
