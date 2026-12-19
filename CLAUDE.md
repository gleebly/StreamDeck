# DeckStream project rules

- **Push every update:** after each commit on `main`, run `git push origin main` (GitHub: gleebly/deckstream). The user wants GitHub to stay current without asking.
- **Never let a local test play the stream's sound:** the host streams the PC's own audio, so a local player loops it at the user. Run any browser or client on the PC with `--mute-audio`.
- **Check for a live stream before GPU, network or sound tests:** look for a `quality:` line newer than 15 s in `~/.local/state/deckstream/host.log`, and keep checking during the test.
