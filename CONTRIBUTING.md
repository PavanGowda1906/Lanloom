# Contributing

Thanks for helping. Lanloom was developed on one Mac, so what helps most right now is hearing how it does on others.

## Report a bug

[Open an issue](../../issues/new/choose). Read log lines before you post them: they can contain device names and
addresses. Security problems go [here](SECURITY.md) instead.

## Change something

1. For anything bigger than a small fix, open an issue first, so that nobody works for nothing.
2. Read [docs/development.md](docs/development.md) to build and test. [PLAN.md](PLAN.md) has the design; its rules
   for the phone link (O-R1 to O-R6) are hard limits.
3. Before you open the pull request:

   ```sh
   cargo test --workspace
   scripts/clippy.sh
   swift test --package-path macos/Lanloom
   ```

4. Say in the pull request what you tried on a real Mac, with which phone, and what you could not try. The tests use a
   model of a Mac and cannot answer that.

## Rules the code follows

- **Anything changed on the user's system is written down first and undone on stop**, also after a crash.
- **The root service parses no network packets.** That belongs in `lanloom-dataplane`.
- **No shell commands built from input.** System commands go through the guard in `backend-macos/src/mac/cmd.rs`.
- **No `unwrap` or `expect` outside tests.** The linter refuses them.
- A bug fix comes with a test that fails without it.

By contributing, you agree that your work is released under the [MIT license](LICENSE).
