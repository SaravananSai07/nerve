# Testing

Three layers, from cheapest to most realistic. CI runs the first two; the
third uses real Claude sessions and your desktop, so it's a manual
checklist for changes that touch discovery, actions or the bridges.

## 1. Unit and integration tests

```bash
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

These cover parsing, state mapping and the UI actions (`app::app_tests`
drives `App` through the same `apply_discovery` path production uses).
Discovery tests build a fake Claude root in a tempdir with a fixture
process table, so they never read your real `~/.claude`.

## 2. Linux end-to-end (Docker)

```bash
docker build -t nerve-linux-e2e tests/linux
docker run --rm -v "$PWD":/src:ro nerve-linux-e2e bash /e2e.sh
```

Runs in about a minute after the first build. It uses Rust 1.85 (the MSRV)
with real procps, inotify, tmux and an X11 clipboard (Xvfb + xclip), plus
stand-ins for `claude`, `codex` and `notify-send`, so no agent account is needed.
It checks:

- the build, clippy and tests on Linux at the MSRV, with `--locked`;
- `ps` parsing, both config roots (`~/.claude`, `$CLAUDE_CONFIG_DIR`), and
  dropping daemon-spawned `claude` processes;
- new sessions appearing within 2 s via inotify in both roots;
- notifications carrying the waiting reason;
- the clipboard fallback (with the job's `CLAUDE_CONFIG_DIR` pinned) and
  `claude attach` in a tmux split;
- the session panel naming a background job's folder and what it waits for;
- `t` choosing the correct Codex writer among two same-folder tmux windows;
- SIGTERM reaching only the targeted session;
- nerve exiting after its tty dies (the watchdog), including when the
  tmux server is killed outright.

To iterate faster, keep the build and crate caches between runs:

```bash
docker run --rm -v "$PWD":/src:ro \
  -v nerve-linux-target:/target -v nerve-linux-cargo:/usr/local/cargo/registry \
  nerve-linux-e2e bash /e2e.sh
```

CI runs it as the `linux-e2e` job.

## 3. Manual checks with real Claude sessions

Use these when changing state detection, actions, or the Ghostty / tmux
bridges. They cost a few cents of Haiku usage.

### Setup

Work in throwaway directories and a separate nerve config, so nothing
touches your real sessions or settings:

```bash
T=$(mktemp -d); mkdir -p $T/cfg $T/wait $T/bg $T/bin
cargo build --release; NERVE=$PWD/target/release/nerve
# Record notifications instead of showing them:
printf '#!/bin/sh\necho "$*" >> %s/notifications.log\n' $T > $T/bin/terminal-notifier
chmod +x $T/bin/terminal-notifier
printf '[notifications]\nsound = false\n' > $T/cfg/config.toml
```

Claude only runs in trusted folders: start `claude` once in each of
`$T/wait` and `$T/bg` and accept the prompt. Run nerve with
`PATH=$T/bin:$PATH NERVE_CONFIG_DIR=$T/cfg $NERVE`, keeping your usual
`CLAUDE_CONFIG_DIR` if you set one.

Only one nerve can run at a time (it holds a lock): quit your normal
instance first, and after `pkill -x nerve` wait for it to exit before
starting another.

### Terminal session (tmux)

```bash
tmux -L nt new-session -d -s main -c $T/wait "claude --model haiku"
tmux -L nt new-window -d -n nerve "PATH=$T/bin:\$PATH NERVE_CONFIG_DIR=$T/cfg $NERVE"
tmux -L nt attach
```

| Step | Expect |
|---|---|
| Prompt: *Use the AskUserQuestion tool to ask me whether I prefer tea or coffee.* | The row moves to **Needs you** with ● and its options under it; `$T/notifications.log` gets `Question on <host>` |
| `1` in nerve | The answer reaches Claude and the row goes back to **Working** |
| `Tab` to Settings, tick this device under **Finished turns**, `Tab` back | Every row carries ⚑ |
| *Run this bash command: curl -sI https://example.com* | ◆ in **Needs you**; a `Permission on <host>` notification |
| Approve it, with the panel closed (`Esc`) | The row goes to **Working**, then **Idle**; a `Finished on <host>` notification (none while the session is open in a focused nerve) |
| In nerve: `/` to find it, then `x` and `y` | The footer asks `Stop <name>?`, then says `Stopped <name>.`; the process exits |
| `claude --resume <id>` in the same folder, then `x` and `y` again | Stop works on the resumed session too |

### Background job

```bash
cd $T/bg && claude --bg --model haiku --permission-mode bypassPermissions \
  "Use the Bash tool to run exactly: for i in \$(seq 1 60); do echo tick \$i; sleep 3; done"
```

| Step | Expect |
|---|---|
| Find its row | Under **Working** (cross-check `claude agents --json`) |
| A job that asks a question | Under **Needs you** with its question, matching `claude agents` state `blocked` |
| `t` in tmux | A split opens running `claude attach <job>`, attached to the job |
| `t` outside tmux | The footer says `Copied CLAUDE_CONFIG_DIR=… claude attach <job>. Paste it in any terminal.`; the command is on the clipboard |
| `Enter` | The panel shows the job's folder, its question and the transcript |
| Start nerve with the *other* `CLAUDE_CONFIG_DIR`, then `x` and `y` | Still stops the job: CLI calls target the job's own config dir |
| `x` and `y` | `Stopped <name>.`; `claude agents --json --all` shows `stopped` |

Clean up with `claude stop <id>` and `claude rm <id>` for each job.

### Statusline hook

```bash
SET='{"statusLine":{"type":"command","command":"NERVE_CONFIG_DIR='$T'/cfg '$NERVE' statusline"}}'
cd $T/wait && claude --model haiku --settings "$SET"
```

Send one prompt. Claude's status bar shows `Haiku 4.5 · ctx N% · $X`,
`NERVE_CONFIG_DIR=$T/cfg $NERVE --list` shows the same `ctx N% | $X`, and
the session's panel shows the same cost. `--settings` applies only to that session; your
settings.json is untouched.

### Ghostty (macOS)

Run nerve and a Claude session side by side in a new Ghostty window
(split right), with nerve started as in the setup above. Make the Claude
session ask a question (tea or coffee, as above), then focus nerve.

| Step | Expect |
|---|---|
| `t` on the Claude row | Focus moves to the Claude split |
| The waiting notification | Its `-execute` is `nerve --land <host>/<id> --focus 'ghostty:<id>'`; running that command focuses the split, and nerve opens the session, lit up |
| `P`, then `y` | The panel shows the Claude screen (the question is visible); focus returns to nerve |
| `Esc` | Back to the transcript, showing your prompt |
| `x` and `y` | SIGTERM; the Claude process exits |

You can check focus without looking:
`osascript -e 'tell application "Ghostty" to get id of focused terminal of selected tab of front window'`.
`P` depends on Ghostty's accessibility layout, which changed in 1.3, so
recheck it after Ghostty upgrades. It also needs Accessibility permission
for the terminal running nerve.

### Desktop app (macOS)

With a session open in the Claude desktop app, `t` brings the app
forward; `x` is refused with *A desktop session: close it in the Claude
app.*

### Devices, requests and synced folders

Three devices on one machine, each with its own `HOME` and
`NERVE_CONFIG_DIR` and a private relay (`nerve sync serve-relay`). Pass
`--no-service --no-claude` to every scratch `nerve connect`, or it
installs a launchd job and the Claude mod for that scratch device. Run
beta's and gamma's agents headless (`nerve sync agent`) and open the
TUI as alpha.

| Step | Expect |
|---|---|
| Settings, `c`, Show a code | The code, `It works once, for 10 minutes` |
| `nerve connect <code> --no-service --no-claude` (as beta) | Beta prints three words; alpha's box turns into `beta wants to connect` with the same words |
| `y` | Beta prints `Connected to alpha`; Settings lists beta |
| `nerve connect --with now --no-wait …` (alpha), then on gamma's TUI: `c`, Enter a code, paste it | Gamma offers `[×] beta`; Enter shows the words; alpha's Needs you shows `gamma wants to connect` |
| `y` on that row | Gamma joins alpha and beta; their fleet.toml lists `closed = ["gamma"]` |
| `nerve sync <dir> --with alpha` (as beta) | Alpha's Needs you: `beta wants to sync <dir>`, with where it lands and its size; beta's Sync page: `Waiting for a yes for alpha` |
| `↵`, `↵`, `j`, `↵` | It lands, and both fleet.toml folders say `others = "inside"` |
| `nerve sync <sibling dir> --with alpha` (as beta) | Syncs at once, no request |
| `a` on the Sync page, through the four steps | The other device joins without asking |
| Edit a file on beta | It reaches alpha; `v` on alpha lists `Replaced by beta`; `↵` puts it back and beta gets it too |
| Change the same file on both within 2 seconds | Both keep both versions, one as `<file>.conflict-<device>` |
| `f` on gamma in Settings, then `y` | Alpha and beta both drop gamma |
| `x` on a folder, then `y` | Alpha stops syncing; beta drops the folder too (`nerve folders`) |
| `p` on a session in a synced folder, then the folder option | The box warns `Stops syncing <path>.`; keeping it private stops syncing |

## 4. Local Codex and mixed sessions

`cargo test --all-targets` includes a temporary Unix WebSocket owner. It
checks read-only method order, paging, interleaved status and approval
messages, transient lookup errors, interrupted turns, bounded incremental
history, oversized replies and stale selections. A separate action test
checks the exact write parameters, changed turns, waiting flags, ambiguous
replies and losing the connection after a write. UI tests cover frozen drafts,
confirmation, reconnects and duplicate keys. Tests also use real
file descriptors with a synthetic process table to distinguish writers
from readers and verify cleanup and deduplication. No Codex install needed.

For a manual run, follow [Local Codex sessions](DEPLOYMENT.md#local-codex-sessions).

1. Without a `[codex]` section, start nerve and one Claude session, then
   run `codex` in the same folder and send a prompt. Check `--list`, `--dump`
   and the TUI labels after a process scan. Close Codex: an old saved file
   alone must not keep it visible. Repeat with Codex started first.
2. Cycle `g` and restart. The selection should survive regrouping; grouping
   should survive restart. Check `f`, `/codex` and `!`. Needs you stays
   first; filtering it out should show a hidden attention count.
3. At 120 and 80 columns open Codex, run a turn, scroll, expand tools with
   `e`, and switch sessions rapidly. Only the selected chat should appear.
   While waiting for permission, check `i`, `1`, `x` and `H` cannot act. Answer in Codex.
4. Optionally run `codex app-server --listen unix://` in an isolated home
   and `codex --remote unix://` with the same home. Expect one row, even if
   a writer is also visible. With `socket = "default"` pinned, stopping the
   test owner should leave offline rows and no finish alert. Check that
   `enabled = false` restores the original Claude-only CLI output.
5. Send two distinct prompts without renaming a standalone session. Its title
   should not change to the follow-up. On a shared server interrupt a turn,
   restart nerve, then check its detail and `--list` for `Interrupted` (not
   a successful completion). No historical finish notification should fire.
6. With a test owner, count `thread/items/list` requests. After the initial
   load of an unchanged working chat with stable item IDs expect one page of
   four per second, none when closed or unfocused. A history frame over 1 MiB
   should yield a size notice, not a retry loop; open another thread to check
   that its transcript still works after reconnection.
7. In two terminals in the same directory, start two Codex conversations.
   Expect two user rows and no extra `thread_title` rows. Close one terminal:
   a shared owner can keep its thread loaded. `codex resume <id>` should
   keep the ID; `codex fork <id>` should create a distinct one. Repeat with
   `codex --no-daemon` for a writer-only test on a supporting version.
8. With a test owner returning 50 idle threads, delay each response by
   130 ms. Expect the interactive list to populate on one connection even
   though the complete refresh takes over 12 seconds. Count connections,
   not just the final rows; one-shot commands have a shorter total limit.
9. With **Finished turns** enabled and the chat closed, observe a running
   turn, then complete it. Expect one alert for a confirmed owner success,
   none for a failure or for a transcript-only session. A late assistant or
   tool event must not restart a completed or interrupted turn.
10. Count `thread/read` calls for a loaded `thread_title` helper. During
    incremental updates to a user thread, expect no repeat helper reads
    before the next full refresh. Close the helper and reuse its ID for a
    user thread: the new conversation should appear.
11. In the same tmux session as nerve open two standalone Codex CLI panes
    in the same folder. Press `t` for each. Check the exact pane is focused,
    including across windows. Close a target before pressing `t`; nerve must
    not switch to the other session. Repeat on macOS with two Ghostty tabs
    outside tmux. A shared server without a terminal binding should show
    neither the shortcut nor a jump. A pinned offline row should explain why.
    Run `/new` in a standalone CLI. Before sending a prompt, `t` may focus
    the CLI but should not change the conversation. Once the same CLI holds
    both conversations open for writing, verify `t` refuses either target,
    even if the list hasn't refreshed yet.
12. Scroll up during an active Claude or Codex conversation. Add a message:
    the visible text should stay put with **New messages** above the footer.
    Switch tabs and return. `End` clears the notice and resumes following.
    With a test server update a running command in place to exit 101; check
    that the summary changes but no new-message notice is raised.

13. With two ordinary CLI sessions on a supporting automatic server, select
    one and press `r` while idle. Send a harmless message with `Enter`.
    Check the original CLI and the other conversation. During a long turn
    try `r` to steer, then `x` and `Esc` to cancel, and `x` and `y` to
    interrupt. Only the chosen turn should stop. Repeat at 80 columns.
14. Finish a turn in Codex and start another while composing a steer or
    confirming an interrupt. The replacement must be untouched. Check the
    unsent text is still available. Disconnect and reconnect the server
    during submission: no automatic retry. Repeat on a pinned socket and
    standalone writer: neither should offer direct input.

15. On a directly interactive thread press `R`, cancel, then rename. Check
    the original CLI title and that no turn started. A blank, multiline or
    over-240-byte name must not be submitted.
16. Pair two disposable devices via a local relay. Test once with the TUI as
    publisher and once with a separate service. [Change sharing](DEPLOYMENT.md#sharing-codex-previews)
    from off to titles to messages, hide one thread, then switch off. Verify
    both `sync status --json` and the peer's Sessions: no first-prompt title
    fallback, no tools, only the open chat's tail and no remote shortcuts.
    Repeat with an older peer; ordinary Claude state should still arrive
    when Claude sharing is Full.
17. In **Settings → Sharing from this device** verify Claude Code Full and
    Codex Off by default. Try `←`/`→`, cancel with `Esc`, then apply with
    `Enter`. Restart and check the saved levels. With a full remote Claude
    chat open, lower Claude to Messages, then Titles: controls and full chat
    must disappear, then the snippets. Verify Off withdraws the row and Full
    restores it. Stale Fetch, Send and Stop requests must be denied below Full.
    Changing Claude must leave Codex unchanged and vice versa. Repeat with
    a separate service and confirm a failed save never reports success.

## 5. Selecting and copying in Sessions

At 80 and 120 columns, click a session with a title longer than the row and
press `c`. Paste into a text editor: expect the full title, not the agent
label, truncation mark or project. A click alone must not open a session or
answer a prompt. Double-click the same session: expect a split at 120
columns and a full-width chat at 80. Two quick clicks on different sessions
must only select the second. In a split, clicking another row changes the chat.
Drag backwards across a chat line, including a wide character. Only the chat
should be highlighted. Press `c` to copy that text. Repeat with `Esc` instead:
the highlight should clear without touching the clipboard or closing the chat.
Check that the wheel still scrolls the pane under it.
