# DeskPincer

A Rust app for macOS and Windows that lets an AI operate the computer. `README.md` has the user documentation, and a table under "Code" of what each file does.

## Checks before every commit

Run these at the same time; all must pass without warnings:

```sh
cargo test
cargo check --target x86_64-pc-windows-msvc
cargo check --tests --target x86_64-pc-windows-msvc
```

- A Mac can type-check the Windows code but not link or run it. Say plainly what was not tried on Windows.
- `src/macos/` and `src/windows/` offer the same functions. A change to one usually needs the other.
- `the_same_steps_send_much_less` limits the size of the prompt and tools. If it fails, shorten the text; do not raise the limit.
- Tests marked `#[ignore]` use a real provider and real tokens. Run them only when asked, or after changing how a provider is started (see "Code" in the README).

## Repeated tasks

### Add a slash command

1. Add it to `What`, `KNOWN` and `run` in `src/commands.rs`.
2. If it changes how the AI works, add it to `is_change`, so that it waits until the work is done.
3. Add it to the table under "Commands" in the README. A test checks this.

### Change what is sent to the provider

Update the table under "What stays on your computer and what is sent" in the README, and mention it under "Good to know" in the next release notes.

### Release

Only when the user asks. The Mac app is built, signed and published from the user's Mac, not by GitHub's runners. The Windows program still comes from the GitHub workflow, because it cannot be linked on a Mac.

1. **Version.** New features raise the middle number, fixes alone the last. Set `version` in `Cargo.toml` and run `cargo build` so that `Cargo.lock` follows.
2. **Commit** on a branch `release-X.Y.Z` as `Release X.Y.Z: <what changed, in a few words>`, after the checks above.
3. **Write the release notes** (see below) before anything is published.
4. **Build the Mac app** from a clean checkout of that commit (`git worktree add --detach <temporary folder> HEAD`) with `scripts/bundle.sh`. Then sign it ad hoc like every release so far, because the script picks a personal certificate if there is one, which would put the user's name in the app:
   `codesign --force --options runtime --entitlements scripts/entitlements.plist --sign - dist/DeskPincer.app`
   Check it with `codesign --verify --deep --strict`, and that `deskpincer version` prints the new version.
5. **Zip it:** `ditto -c -k --keepParent dist/DeskPincer.app DeskPincer-vX.Y.Z-macos-arm64.zip`
6. **Merge and tag.** Push the branch, open a pull request, merge it, and check that `master` has the same tree as the commit that was built. Tag `vX.Y.Z` and push the tag, which starts the workflow.
7. **Get the Windows program.** As soon as the `windows` job has succeeded, cancel the run, or it publishes its own Mac build. Then `gh run download <id> -n windows`. If the job fails or stalls, stop and tell the user: never publish without Windows.
8. **Sign both zips** with the user's update key (`~/deskpincer-update-key`; never print, copy or commit it):
   ```sh
   shasum -a 256 $zip > $zip.sha256
   openssl pkeyutl -sign -rawin -inkey ~/deskpincer-update-key -in $zip -out $zip.sig
   openssl pkeyutl -verify -rawin -pubin -inkey scripts/update-public-key.pem -in $zip -sigfile $zip.sig
   ```
9. **Publish** all six files: `gh release create vX.Y.Z <files> --verify-tag --title vX.Y.Z --notes-file <notes>`. Never use `--generate-notes`: it only lists pull request titles. If the workflow published after all, replace its notes with `gh release edit vX.Y.Z --notes-file <notes>`.
10. **Check what users get:** download the files from the public page, verify checksums and signatures, and start the Mac app with `version`. Remove the temporary worktree.

### Write release notes

They are for people who use DeskPincer, not for developers. Read the whole diff since the last tag (`git diff vLAST..HEAD`), not only commit titles, and leave out what users cannot notice.

- Start with one sentence that sums up the release.
- Then these sections, leaving out empty ones: **New**, **Improved**, **Fixed**, **Good to know**, **Get it**.
- Each point starts with the benefit in bold, then says in a sentence or two what is different, with an example where that helps. No file names, function names or pull request numbers.
- Under Fixed, describe what went wrong as the user saw it. Name the system if only one is affected.
- "Good to know" is for changes to privacy, settings or behaviour, and for what was not tested. Be honest; claim only what was measured, and say how sure it is.
- "Get it" names the file for each system and says how to update.
- End with the link that compares this version with the last.

The notes of [v0.8.0](https://github.com/zen-builds/DeskPincer/releases/tag/v0.8.0) are the example to follow.
