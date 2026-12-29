# Commands

Commands are entered from normal mode by pressing `:`.
While typing a command, inline editing shortcuts are available (`Ctrl+A/E/B/F/W/U/K/H/D`, `Alt+B/F`, arrow keys, and Home/End). `Up` / `Down` traverse history entries matching the typed prefix, while `Ctrl+P` / `Ctrl+N` traverse the full session-local command history.
Ordex also opens command completion automatically while you type command names, file paths, and session names. `Tab` cycles forward through the visible suggestions, `Shift+Tab` cycles backward, and the highlighted suggestion previews directly in the prompt until you cycle back to the no-selection state or execute the command with `Enter`. The popup shows canonical command names such as `:quit` and `:edit`; shorter aliases like `:q` and `:e` remain accepted when typed manually.

| Command | Effect | Example |
| --- | --- | --- |
| `:w` | Save current buffer to disk, ensuring the file ends with a newline | `:w` |
| `:e {path}` | Open another buffer for a path and switch to it | `:e notes.txt` |
| `:e` | Reload the current file from disk; asks before discarding unsaved edits | `:e` |
| `:e!` | Force-reload the current file from disk without save confirmation | `:e!` |
| `:alternate` / `:A` | Open the corresponding source/header interface file in the same directory when it exists (for example: `main.h -> main.cc` then `main.cpp`, `main.cxx`, `main.c`) | `:A` |
| `:new` | Open a new unnamed buffer in the current single-pane editor | `:new` |
| `:bn` | Switch to the next open buffer | `:bn` |
| `:bp` | Switch to the previous open buffer | `:bp` |
| `:ls` | List open buffers on the message line | `:ls` |
| `:bd` | Close the active buffer; prompts when it has unsaved changes | `:bd` |
| `:q` | Quit editor; prompts to save when there are unsaved changes | `:q` |
| `:q!` | Quit immediately without saving | `:q!` |
| `:wq` | Save, then quit | `:wq` |
| `:wall` / `:wa` | Save every modified named buffer and restore the original active buffer | `:wall` |
| `:x` | Save the current file only when modified, then quit | `:x` |
| `:undo` / `:u` | Undo the most recent change | `:u` |
| `:redo` / `:red` | Redo the most recently undone change | `:red` |
| `:rename {new_name}` / `:ren {new_name}` | Rename the LSP symbol under the cursor | `:ren helper_total` |
| `:diagnostics` / `:dia` | Open the active-buffer diagnostics picker | `:dia` |
| `:next-diagnostic` / `:dn` | Jump to the next diagnostic in the active buffer | `:dn` |
| `:prev-diagnostic` / `:dp` | Jump to the previous diagnostic in the active buffer | `:dp` |
| `:grep {pattern}` / `:gr {pattern}` | Search file contents with a regex, then open an async fuzzy-filterable results picker | `:gr target_value` |
| `:reload-config` / `:rc` | Reload the active config file from disk | `:rc` |
| `:pwd` | Show the current working directory | `:pwd` |
| `:save-session {name}` / `:ss {name}` | Save the current project session under a name | `:ss my-worktree` |
| `:open-session {name}` / `:os {name}` | Reopen a named project session and restore its working directory | `:os my-worktree` |
| `:delete-session {name}` / `:ds {name}` | Delete a named project session from disk | `:ds my-worktree` |
| `:{number}` | Jump to a line number | `:1`, `:50` |

Long-form aliases are also available: `:edit`, `:buffer-next`, `:buffer-prev`,
:edit!`, `:buffers`, and `:buffer-delete`. Short aliases are available for most longer
commands, including `:cq`, `:up`, `:u`, `:red`, `:ren`, `:dia`, `:dn`, `:dp`,
`:gr`, `:rc`, `:ss`, `:os`, and `:ds`. `:wa` is an alias for `:wall`, and `:e!`
is an alias for `:edit!`. `:A` is an alias for `:alternate`.

LSP rename applies the returned workspace edit directly in Ordex. Open buffers are
updated in memory, and unopened files touched by the rename are opened as buffers
and edited there instead of being written on disk immediately. While the language
server reports that it is still loading the project, the rename waits for it, so that
no file is missed.

`<Space>a` opens an LSP code-action picker for the current cursor context. Ordex
applies supported edit-bearing actions through the same workspace-edit path as
rename, and command-driven or resource-operation actions are unsupported.

When the active language server publishes diagnostics, Ordex stores them per file, renders
gutter markers plus curly underlines for the active buffer, and exposes them
through `:diagnostics`, `:next-diagnostic`, and `:prev-diagnostic`.

`:grep {pattern}` opens a two-stage content-search flow. The command text is
treated as a regex, starts an asynchronous recursive search rooted at the
current working directory, and opens the search-results picker immediately so
matches can stream in while you keep filtering. Normal mode also provides
`<Space>/` as a shortcut that opens command mode prefilled with `:grep `, and
`<Space>*` as a shortcut that runs `:grep \b<word>\b` for the identifier under
the cursor, or for the next same-line identifier when the cursor is on
whitespace or punctuation.

The search picker fuzzy-filters the streamed match rows, shows one row per
matching line, and jumps directly to the selected file position on `Enter`.
Ordex prefers `rg` when it is available on `PATH` and falls back to `grep`
otherwise. By default the search skips hidden and ignored files.

Open buffers also appear in the persistent top-row tab strip, which follows the
same open-buffer order as `:bn` and `:bp`. The buffer switcher pins the active
buffer first and then prefers recently visited named buffers.
