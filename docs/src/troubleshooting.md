# Troubleshooting

## Terminal Looks Corrupted After Exit

This can happen if the process is interrupted unexpectedly. Reset the terminal:

```bash
reset
```

## Key Presses Do Not Behave as Expected

- Confirm you are in the expected mode in the status bar.
- Use `Esc` to return to normal mode, then retry.

## File Did Not Save

- Verify you used `:w` or `:wq`.
- Check write permissions for the target path.
- Confirm the status/message line for save errors.

## Overlay Says "waiting for cargo metadata"

- Ordex asks Cargo for the workspace of a Rust file before it starts `rust-analyzer`, and shows this line when the answer takes more than a second.
- The usual cause is `rustup` installing the toolchain that `rust-toolchain.toml` pins, which can take minutes.
- You can keep editing and saving. Lookups such as go-to-definition run once Cargo has answered; completion and signature help stay off until then.

## Configuration Warnings at Startup

- Ordex prints configuration warnings to stderr and still starts when recovery is possible.
- Ordex waits for Enter before opening the TUI when warnings are present.
- Check for unknown keys, invalid values, or missing include files in your config.
- Warnings include source location (`path:line[:column]`) and the original config line.
- If a keymap does not apply, verify the action/key syntax and mode section.
