## v0.1.2 12 Dec 2026

#### Subagents

- The main agent can start native subagents in the background (`spawn_agent`), steer them while they work or ask follow-up questions in the same thread (`send_agent_input`), wait for any or all of them (`wait_agent`) and close finished threads (`close_agent`). Idle threads keep their context and free up a slot for other tasks.
- Each thread keeps its original **Subagents** card across follow-ups. The card stays live after the main agent replies. Click it to inspect the full run in a side tab, or use **Cancel** to stop the current turn. File changes collected together are shown on the card of the subagent that made them.

#### Tools & file changes

- The agent can run interactive commands in a terminal session (`exec_command`), then send input, check for more output or stop the process (`write_stdin`). Long output keeps both the beginning and the end so the initial command output and final errors stay visible.
- In Git projects, **Changes** now includes file edits made by shell commands, even when a command fails partway through. You can review and revert those edits without disturbing the Git staging area. Snapshot tracking skips files larger than 2 MiB.
- The new `apply_patch` tool can create, edit, move and delete files in a single patch. ZP checks every change before writing any files.

#### Context & prompt caching

- Click the context indicator in the status bar to open **Context & Cache Details**. See how much space the system prompt, chat history, files and latest response use, along with the cache hit rate, estimated savings, token totals and cost.
- ZP keeps the start of the system prompt stable so providers can reuse cached input. Changes to project instructions, skills, permissions and Plan mode are sent as incremental updates.

#### Providers & models

- Signing in to **OpenAI Codex** in the app or CLI now fetches the models available to your account, including models missing from the built-in list. To update an existing sign-in, choose **Refresh Models** in **Settings → Providers**.
- Custom and newly discovered models now accept image attachments when their provider leaves the supported input types unspecified.

#### Interface

- Added icons for individual status bar metrics.
- Improved Chinese, Japanese and Korean text rendering on macOS and fixed tabs and control characters appearing as missing-glyph boxes in text fields and other views.

## v0.1.1 03 Dec 2026

#### Interface

- Split conversation panes horizontally or vertically (**Split Right**, **Split Left**, **Split Up**, **Split Down** from the **View** menu, command palette, or `⌘K` / `Ctrl+K` + arrow keys). Each pane has its own tab bar; tabs can be dragged between panes or dropped on a pane edge to split it, dividers can be dragged to resize panes, and the split layout persists per project window.
- Dock the **Session list** (default left) and **Changes** / Git panel (default right) to either window edge in **Settings → Appearance → Panel positions**.
- Adjusted status bar spacing and added a dedicated active icon color (`status_bar_active_icon`) for active status bar toggles.
- Shortened the provider sign-in hint in **Settings → Providers**.

#### Editor & Diffs

- Edit working-tree diffs in place with a new syntax-highlighted code editor, save changes to disk (`⌘S` / `Ctrl+S` or **Save**), and get Save / Discard / Cancel prompts when closing or switching files with unsaved edits.
- Open a `write` or `edit` tool call's diff directly from the card header, and click the **Show N more files** overflow row in a turn's changes summary.

#### Subagents

- Subagents can now be given optional write access to edit files (`edit`, `write`) and run commands (`bash`) under the main agent's permission mode — toggled globally for **Follow main model** or per profile in **Settings → Subagents**. Subagent file changes are shown, recorded in the turn's changes, and revertible.
- Parallel subagent calls in a response are grouped into a card grid inside a **Subagents** frame; clicking a card opens a side panel with a tab per run showing its task, thinking, answers, tool calls, and diffs.
- Subagent task profiles can run on external agent harnesses via the `agy` CLI: configure the harness in **Settings → Third Harness** (command path, write mode — **Accept edits**, **Auto**, or **Skip permissions** — `--sandbox`, and model list), pick external models in profile model pickers, and inspect their runs in the subagent side panel alongside native runs.

#### Permissions

- Read-only tools (`read`, `grep`, `find`, `ls`) can access user skill directories without asking, while writes to those directories and reads of other files in the data directory remain out of scope.

## v0.1.1-rc.2 24 Nov 2026 `0a7d9e8`

#### Plan mode

- `/plan` (or `/plan <goal>`) switches the conversation to read-only **Plan** mode: the agent can inspect the project (`read`, `grep`, `find`, `ls`) and clarify choices with `ask`, without editing files, running commands or starting subagents. Close the **Plan** chip in the composer to leave it.
- Calling `submit_plan` ends the run, renders the plan as Markdown, saves it under `plans/` in the data folder and asks what to do next: **Execute** implements it in the current conversation, **Clear Context & Execute** runs it in a new tab with the same model and thinking level, **Show Markdown File** reveals the saved file and **Cancel** exits Plan mode.

#### Conversation

- Typing `$` completes skills at the caret anywhere in a message. Referencing `$name` in a prompt (including inside `/template` arguments and in `zp-cli run`) loads that skill's instructions once, alongside `/skill:name`.
- While the agent is working, **Queue** stays beside **Stop** and waiting messages are listed above the composer with their attached images. Each queued message can be edited in place (**Edit**, holding it and any messages behind it in order), returned to the draft with its images (**Withdraw**) or sent immediately (**Interrupt & Send** while running, **Send Now** once idle).
- Open `edit` and `write` tool cards show read/write progress and preview the streamed text (or the original block while its replacement streams in or is removed) until the final diff is ready. Finished `read` cards and the full-size diff view (unified and side by side) syntax-highlight code up to 256 KB.
- Retrying a failed or aborted response records its file changes as a separate group (`Turn N retry M`) with its own changes summary, diff, revert and checkpoint restore, instead of combining them with earlier attempts in the turn.
- Closing a completed task list above the composer is remembered per session across restarts.

#### Git

- The star button in the Git panel's commit box writes a commit message from what would be committed — the staged diff, the tracked changes under the project folder when nothing is staged (including through symlinked project paths) or the last commit and staged changes when **Amend** is on — in a short-lived read-only session. Choose a dedicated model in **Settings → General → Commit message model** (`commitModel`) or keep the default model; an unavailable configured model is reported as an error instead of sending the diff elsewhere.
- While the Git panel is visible, ZP watches the worktree and Git metadata (including linked worktrees and submodules, respecting `.gitignore` and exclude rules unless a file is force-tracked) and refreshes status or history automatically as files, the index, `HEAD` or refs change.

#### Permissions

- Each session gets a private scratch directory (when `permissions.tempDirectories` is enabled, as by default), shared with the model for session-specific temporary files and removed when the session closes. Verified `rm` of literal paths inside it runs without asking even in **Ask** mode, and symlink checks prevent removals from escaping allowed roots or deleting a root itself.
- The shell classifier parses heredocs (`<<`, `<<-`, quoted and unquoted delimiters), compound statements (`if`, `for`, `while`, `until`, `case`, subshells, functions, `{ … }`, arithmetic) and read-only `sed -n` line ranges (`Np`, `N,Mp`). In **Auto-approve edits** and **Auto-review**, `cat` writes to literal paths in the project (such as from a heredoc) run without asking; shell syntax whose effect cannot be verified always asks you directly.
- **Auto-review** with Jev asks separate questions for six concrete hazards (writing outside the project, reading credentials, sending project data out, changing a remote service, changing the system and losing data Git cannot restore), explicit user constraints and whether the command serves the task or is routine work, naming the specific doubts when handing a call to you.

#### Interface

- The status bar shows time to first token (`TTFT`) for each model request alongside output speed, and includes a button next to the terminal toggle to show or hide the session list sidebar.

## v0.1.1-rc.1 23 Nov 2026 `2aca234`

#### Providers and models

- The custom provider form warns when a typed header looks like a secret (headers are stored in plain text in `settings.json`; secrets belong in the API key field) and when a saved key would be sent to an `http://` endpoint unencrypted. Testing a changed base URL asks for the key again instead of sending the stored one to a new destination.
- Fixed a new provider's API key not being stored when the provider was saved for the first time.
- Synced model data no longer brings a request endpoint into a provider that did not set one itself.
- OAuth logins keep token lifetimes and device-poll intervals within what each provider accepts.
- A streaming response that goes silent times out and the request is retried; only requests that never reached the server are retried, so nothing runs or is billed twice.

#### Permissions and tools

- **Auto-review** can now judge calls with TypeSafe's Jev service, configured in **Settings → Permissions**.
- The review prompt was reworked and the review model must end with a clear verdict, so an inconclusive answer no longer stalls the approval card.
- In **Auto-approve edits** and **Auto-review**, routine Git commands (`status`, `add`, `commit`, `diff`, `log`, `fetch`, `clone`, …) and `echo` writes inside the project run without asking. Git that can run other programs (aliases, pagers, hooks, config overrides), history rewriting, and writes outside the project still need approval.
- Subagent tools (`read`, `grep`, `find`) refuse credential files — `.env`, SSH and cloud keys, and the like — even when a path names one directly.
- `zp-cli` asks whether you trust the project before using its instruction files, `.zp` settings, MCP servers, prompts and skills: pass `--trust` to trust it, answer on the terminal, or they are ignored with a notice saying so.

#### Security

- The terminal only opens links it recognizes as safe URLs, and programs running in it can write to the clipboard only through a bounded copy escape (OSC52), capped at 1 MB.
- Pasted or attached images are limited to 5 MB.
- Credentials saved to the keychain are cached and retried later when the keychain is unavailable, instead of being lost or failing outright.

#### Reliability

- Session, settings and state files are written atomically, and data left behind by an interrupted write is recovered or rebuilt instead of breaking the session.
- MCP servers no longer leak: stdio servers (including their whole process tree) are stopped when done, HTTP sessions are ended, and a stalled server cannot hold up shutdown. Slow MCP requests time out with a clear error.
- MCP streams are parsed correctly when events arrive with CRLF line endings or a multi-byte character is split across chunks.
- Restored windows are placed on a display that is actually connected, instead of landing at an off-screen origin after a display was unplugged.

#### Performance

- The app stops re-reading and re-parsing files that have not changed — sessions on disk, Git history and status, diffs and terminal search results — so long projects no longer redo that work on every frame.
- Streaming render output is no longer copied and cached on its way to the screen, cutting memory churn while a response streams in.

## v0.1.0 20 Nov 2026 `00fcb07`

#### Subagents

- The agent can hand read-only research to subagents that work in parallel and report back a conclusion. Turn them on in **Settings → Subagents** (off by default). A subagent can only read the project (`read`, `grep`, `find`, `ls`), optionally limited to the paths the agent names, and sends what it reads to its model.
- **Follow main model** uses the model and thinking level of the current run. **Task profiles** let the agent choose among profiles you set up, each with a purpose, a model (or the main model) and a thinking level; one is the default.
- Tasks start on their own by default. Choose **Ask each time** to confirm each one; the approval card shows the model and its endpoint, what the subagent may read and how much context it gets. A trusted project can turn subagents off, require asking, limit the profiles and tighten the limits in the `subagents` section of `.zp/settings.json`.
- Limits: 4 parallel tasks and 4 tasks per run by default. Model requests per task, a timeout and output tokens per request can be set and have no limit by default; time spent waiting for a free slot does not count toward the timeout.
- A subagent's card stays open while it works, whatever the tool display settings, and shows its latest tool calls and the end of what it is thinking or writing, with a **Cancel** button. When done it shows the time, model requests, tool calls, tokens and cost, the files and searches it used, and its conclusion as Markdown (long conclusions start shortened). A conclusion cut off at the output limit is marked as such; a cancelled task is not shown as a failure.
- Subagent tokens and cost count toward the conversation's totals once a task finishes; they do not count toward its context size.
- `zp-cli run` offers the subagent tool when subagents are enabled, and warns when `--tools subagent` names it while it is unavailable.

#### Permissions and tools

- When **Auto-review** hands a call to you, the approval card explains in plain words what it would do (what it runs, which files or services it touches), next to the review model's reason. Both are written in the language of your request. `zp-cli` prints the explanation too.
- A call the review model is deciding on shows **reviewing…** instead of **running…**; it only runs once allowed.
- The tool calls of one response are checked and run independently: a call waiting for review or approval no longer holds back the others, which run as soon as they are allowed. You are still asked about one call at a time, and approving a command for the session also covers the waiting calls it applies to.
- A command that leaves background processes holding its output returns after 100 ms instead of 250 ms.

#### Context and prompt caching

- Automatic compaction runs inside the agent's run, before each model request, so a long run of tool calls is compacted between steps instead of overflowing. While it summarizes, the composer shows **Compacting the conversation…**.
- When a request does not fit (an overflow error, or a response stopped at the length limit with nothing written and the window full), ZP compacts once and retries; the failed attempt is dropped from the conversation. Rate-limit errors that mention tokens are no longer mistaken for an overflow.
- Summary requests are sized to fit the context window: their output gets a share of the reserve, and the oldest history is cut when even that does not fit. Summaries, reviews and titles do not write to the prompt cache.
- The context size includes the system prompt and tool definitions, and usage measured before a compaction or with another model no longer counts, so the context percentage is right after compacting or switching models.
- **Settings → General → Prompt cache retention**: **Default**, **Extended** (1 hour on Anthropic, 24 hours on earlier OpenAI models, 12 hours on GPT-5.6 and later; cache writes cost more) or **Off** (no cache writes, so every request pays the full input price). `zp-cli` uses the same setting. Custom providers can set `promptCacheKeyMode` and `supportsLongCacheRetention` in `settings.json`.
- The conversation's totals include summary requests and abandoned attempts. The cache percentage in the status bar is that of the latest request; `zp-cli` prints cache reads and writes separately.

#### Conversation and sessions

- Typing `@` completes files at the caret, also in the middle of a message. `@` alone lists the project's top folder; picking a folder inserts it and lists what it contains. Paths with spaces are quoted (`@"docs/my notes.md"`) and attached when sent.
- Thinking blocks are expanded by default. A display you chose in **Settings → Appearance** is kept.
- Hiding a session from the sidebar also closes its tab. If its agent is still running, ZP asks first; keeping it running leaves the session listed.
- In the model picker, **↑** / **↓** move through the list (wrapping around) and **Enter** picks the highlighted model. The current model is highlighted when the picker opens; typing a filter moves the highlight to the first match.
- Models of a gateway or custom provider whose model list carries no prices use the same model's list price (from models.dev or a built-in catalog), so the status bar cost is no longer stuck at $0.0000. Requests already recorded keep their cost of 0.

## v0.1.0-rc.4 19 Nov 2026 `34800d6`

#### Conversation

- Thinking blocks, tool cards, the context summary and the tasks card slide open and shut instead of jumping to their new height, and their chevrons turn as they do. This includes blocks that open while running and close when done. The model, thinking and permission menus and the session tree fade in when opened.
- Messages show when they were sent, and responses when they finished and how long the run took (time spent waiting for approval is not counted). Times from another day include the date. For sessions saved by earlier versions the duration is estimated from the time of the user's message.
- The changes summary under an answer lists the changed files with their added and removed lines: the first three, with **Show N more files** for the rest. Clicking a file opens the turn's diff at that file.
- Tabs in command output, code blocks and messages are drawn as spaces up to the next tab stop instead of as boxes, so tab-separated output lines up in columns. Copying a code block keeps the tabs.

#### Projects

- **Open Folder** in a project window switches that window to the new folder instead of opening another one; a folder that is already open is brought forward instead. If agents are running or terminals are open, ZP asks first, since switching stops them.

#### Permissions

- In **Auto-approve edits** and **Auto-review**, `rm` of files inside the project runs without asking, like other file changes. This applies only when every path is a literal inside the project (no globs or variables, symlinks resolved), and never for the project folder itself. Removals outside the project still need approval. On Windows this requires the bash shell.

#### Performance

- The Git history draws only the commits in view, and the Git view is no longer redrawn while other parts of the window animate. Long histories had made animations elsewhere stutter.

## v0.1.0-rc.3 19 Nov 2026 `7882ba0`

#### Conversation

- Code blocks in Markdown are syntax-highlighted, with a light or dark theme to match the app. Long blocks are highlighted in the background and very large ones stay plain.
- Tool cards and thinking blocks that open only while in progress stay open for at least 1.5 seconds, so quick commands and short thoughts no longer flash open and shut.
- Thinking blocks no longer show leading or trailing blank lines, and an expanded block with no text shows only its header.
- The transcript keeps its scroll position when rows are remeasured while a response is streaming.
- Long API errors (compact JSON, request IDs) wrap inside the response card instead of pushing the **Retry** button out of view.
- The tasks card stays above the composer after all tasks are done, until you close it with its × button.

#### Sessions

- A new session appears in the sidebar as soon as its first message is saved, instead of after the run finishes.
- Deleting a session asks first: **Hide Session** removes it from this project's sidebar and keeps the file, while **Move to Trash** also moves the session file to Trash, which can reduce local usage totals. A busy session cannot be moved to Trash.
- The sidebar says "No sessions yet" when a project has none, and "No matching sessions" only while searching.

#### Packaging and updates

- Linux builds are also published for ARM64 (`aarch64` tarball and AppImage, `arm64` Debian package).
- Release notes on GitHub end with a Downloads section linking each package.
- Clicking the update button in the title bar opens the update dialog reliably; previously the click could do nothing.

## v0.1.0-rc.2 18 Nov 2026 `0d59eaa`

#### Providers and models

- Gateways that resell other vendors' models (such as Command Code) now support thinking levels: models their list does not describe borrow capabilities, thinking levels and limits from the same model in the built-in catalogs or on models.dev.
- Models are sent to the protocol they are served on when the provider's model list says so, e.g. Claude models of a gateway go to `/messages` instead of failing on `/chat/completions`.
- Command Code: no `developer` role (rejected by Qwen models), `max_tokens` instead of `max_completion_tokens`, and `minimal` reasoning is sent as `low`.
- Provider errors show the actual cause: when a proxy only says something like `openai_error` or "Provider returned error", the response body (or OpenRouter's upstream error) is shown with it. A JSON error answered to a streaming request is reported instead of "stream ended without finish_reason".
- The context size no longer reads as nearly empty when a provider reports zero prompt tokens, so automatic compaction still triggers.
- The custom provider form has a **Test** button that lists the endpoint's models with the entered settings, without saving.

#### Permissions

- The auto-review model has its own thinking level (Settings → Permissions, or `permissions.reviewThinking`), off by default.

#### Interface

- Tool call headers line up the tool name, arguments and status on one baseline; this was most visible on Windows.
- Disclosure arrows, picker checkmarks and dropdown arrows are drawn as icons instead of text symbols that looked different on each platform.
- Settings no longer announce every successful change at the top of the page; only errors and shortcut conflicts are shown. Copying the version info shows a check on the button instead.
- The custom provider dialog keeps its buttons in view and scrolls as one area.

#### Packaging and updates

- Fixed the Windows installer build (Inno Setup received a split argument), and the installer icon is now committed instead of generated during the build.
- Linux archives include both the MIT and Apache-2.0 licenses.
- macOS releases can be built without Apple notarization. Such ad-hoc signed copies only accept updates that are intact ZP bundles, and the update prompt explains that macOS will ask again for keychain and folder access. The README explains how to open them.
- `zp-cli models` prints context sizes such as `1.05M` instead of `1.048576M`.

## v0.1.0-rc.1 18 Nov 2026 `cdd2a57`

- First version
