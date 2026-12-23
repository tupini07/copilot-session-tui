# Changelog

What changed in CST, newest first. Written for people using it, not for the code.
Earlier releases: https://github.com/tupini07/copilot-session-tui/releases

## v0.44.1 - 2026-12-23

- A broadcast reaches each session exactly as you typed it, with no label in front.
- A command Copilot left running is listed once in Background work, not again as its shell.

## v0.44.0 - 2026-12-18

- Send one message to every open session: press the prefix twice and type broadcast.
- A broadcast waits for a working session to finish and skips ones holding your draft or question.
- Ctrl+click on a link to a file named without its folder shows it in the file manager.
- Pasting into the scratchpad while typing puts the text where the cursor is.
- A link CST refuses to open is now named in the message, so you can see what it pointed at.

## v0.43.1 - 2026-11-30

- Closing the image viewer no longer leaves strips of the picture on the screen.

## v0.43.0 - 2026-11-27

- Hide a whole project from the session list with h, and bring it back with H then h.
- The line above the list says how many sessions are hidden, and the footer shows the h key.
- A bare folder name in Hidden Path Prefixes now hides that folder wherever it is.
- CST starts on older Linux systems instead of failing with a GLIBC version error.
- Ctrl+click opens a picture whose path is cut by a narrow pane or sits beside the scrollbar.
- Ctrl+click opens the picture you clicked, not the one named on the line above it.

## v0.42.0 - 2026-11-24

- Note: close older CSTs before picking a new theme, since they cannot read the new theme names.
- Choose from twenty themes, with Nu Disco, One Dark, Rosé Pine and GitHub Light among the new ones.
- Star a theme with f in the theme picker to list it first, under Favorites.
- Switch to your next starred theme from Command Search: press the prefix twice and type flip.
- Copilot's grey boxes behind prompts, inline code and the input line now take the theme's tones.
- Faint text and washed-out colours are stronger in every theme, so your theme may look different.
- The typing cursor can be seen on light themes.

## v0.41.0 - 2026-11-23

- Change theme from Command Search: press the prefix twice, type theme, and pick one.
- The background work list shows one row for each job instead of one for each of its processes.
- A session whose Copilot restarted itself lists its running jobs again.

## v0.40.0 - 2026-11-16

- You must give the bot the Pin Messages right once for new Telegram topics to open without a pin.
- Mark what a session is waiting on in the background so its tab shows it, and hear when it ends.
- Ctrl+click a picture path in a session to see the picture inside CST.
- Tables in Telegram arrive where they stood in the message, narrow enough to read on a phone.
- The session list comes back after a search, and a session can be found by its id.
- Deleting a worktree session works after its agent changed branch, and says what will be lost.
- Projects with the same folder name are told apart in the filter and the session list.

## v0.39.0 - 2026-10-27

- Note: a reply sent while a session works now steers that turn. Use /queue to hold it for the end.
- Note: Copilot slash commands from the phone are refused. Use /say to send one anyway, /esc to press Escape.
- Ask a session what it is doing from your phone with /ask, without interrupting it.
- /follow and /peek show the session's screen itself, /peek as a picture, and tables arrive as pictures.
- Each session's Telegram topic wears an emoji chosen for its title and shows typing while it works.
- A turn you start from the phone reports its result to the phone, even for the session on your screen.
- A reply from the phone no longer leaves a draft mark on the tab, and issue numbers in messages open on GitHub.

## v0.38.0 - 2026-10-26

- Headings, lists, bold and code a session writes arrive on your phone as Telegram formatting.
- A question shows every one of its fields with numbered choices on the phone, not only the first.
- Answer a question from the phone, by choice number or in your own words, and it goes into the form.
- Watch a session live with /follow: one message that keeps updating, then ends and says so.
- A reply waiting for a turn to end has a Cancel button, and /queue lists everything still waiting.
- A turn that CST itself started for a GitHub thread wake-up no longer rings the phone when it ends.
- Telegram recovering from a failure no longer leaves a stale line in the status bar.

## v0.37.0 - 2026-10-23

- Get each session's attention events on your phone through a Telegram bot, with the full text it said.
- Reply on the phone and the reply is typed into that session and sent, confirmed with a thumbs-up.
- Pair a private chat, or a group with topics where every session gets its own topic.
- A checklist in Global Settings sets the bot up step by step; cst telegram does the same from a shell.
- A reply that cannot be delivered is refused at once with the reason, instead of waiting somewhere.
- Settings sections scroll to the row you select instead of stopping one row short.
- Text pasted into a session now counts as a draft, so a wake-up cannot be sent on top of it.

## v0.36.0 - 2026-10-21

- Note: comments on a watched thread from anyone but you are now ignored rather than queued for you.
- Thread replies reach their session through long turns, with several CSTs open, and after reopening it.
- Search the help popup with / and jump straight to the key you are looking for.
- Create or add a project from the session picker with P.
- The session list picks up sessions started or deleted outside CST.
- Turn the multiplexer on or off in settings without a restart, and new installs start with it on.
- Ctrl+click a link to an HTML file to open it in the browser.

## v0.35.0 - 2026-10-09

- Note: in the session switcher, Delete closes a session and Shift+Delete ends a tmux one.
- Type in the session switcher to filter it, then pick a session with the arrows and Enter.
- Put several live sessions in one tab, side by side or stacked, and drag borders to resize them.
- Bring a session from another tab into a split, or start a new one there, from the split picker.
- Bring back the tabs of a CST that quit or crashed.
- Switch tabs with Ctrl+Tab and Ctrl+Shift+Tab, as in a browser.
- PR, issue and discussion text in the inspector is shown as formatted markdown.

## v0.34.0 - 2026-10-06

- Sessions can run inside tmux and keep working after CST exits or SSH drops (Linux and macOS).
- Resume a session persistently with t, start one with m, or one in a fresh worktree with M.
- Closing a tmux-backed tab only detaches it; X ends the session for good after a confirmation.
- Restart a crashed or exited session in place by pressing r in its pane.
- Pressing n now asks whether the session should run in the project as-is or in an isolated worktree.
- The footer only shows keys that can do something right now.
- cst doctor reports whether tmux is available for persistent sessions.

## v0.33.1 - 2026-10-02

- Ctrl+click a link in a session to open it, including links that show text instead of an address.
- Web links open on your own computer, even when CST runs on another machine over SSH.
- Clicking a link to a file shows it in its folder instead of running it.

## v0.33.0 - 2026-09-24

- Note: a turn that finishes while you are watching its pane no longer sends a notification.
- A tab no longer keeps spinning after its turn ended while a background shell is still running.
- A stray backspace with nothing typed no longer marks a tab as having an unsent draft.
- A thread notice now survives restarting CST instead of being lost with the comment that caused it.

## v0.32.1 - 2026-09-16

- Thread notices arrive one at a time, instead of several stacked into a single message.

## v0.32.0 - 2026-09-15

- Ask Copilot for a review, and see which review threads are resolved, in the GitHub inspector.
- Filter a pull request's comments to the unresolved ones, and pick which filter you start on.
- A notification no longer lands in the middle of a message you are typing.
- Several replies to one thread no longer arrive stacked into a single message.
- Name a colleague under Trusted Authors so their agent's comments can wake your sessions.

## v0.31.2 - 2026-09-15

- An agent can now post to a thread instead of reporting the command as unavailable.

## v0.31.1 - 2026-09-15

- An agent woken on a thread now sees the whole conversation, discussions included.
- Agents sharing a thread now check what has already been said before answering.

## v0.31.0 - 2026-09-15

- Take part in a GitHub issue, pull request or discussion, and be woken when somebody replies.
- Messages CST will not act on by itself wait under Waiting for you, with how long they have waited.
- A comment from anybody but you never starts a session on its own.
- CST tells you when two agents start going in circles on a thread.
- Turn thread wake-ups off for one repository, whatever your global setting says.
- A session that has finished no longer shows the progress spinner for something it left running.

## v0.30.0 - 2026-09-14

- Choose how far autopilot may carry on by itself, under Max Autopilot Continues in Global Settings.
- Give one repository its own autopilot limit, for a codebase that should stay on a shorter leash.

## v0.29.0 - 2026-09-11

- Run cst doctor to see whether Copilot CLI, gh and Git are set up, and what each one you are missing would give you.
- Hide sessions you never want to see by title or folder, and press H to bring them back temporarily.
- Move a session tab: drag it along the strip, or press prefix m and use the arrows.
- Drag the scrollbars in the issue and pull request viewer instead of only scrolling.
- Edit snippets with the same editor as the scratchpad, arrow keys and all.
- Decide per repository whether its sessions start in yolo mode, whatever your global setting says.
- After updating, CST now shows what changed since the version you were last on.
- Session exclusion filters contributed by Jake Smith.

## v0.28.0 - 2026-09-04

- Tell an unread tab apart from one waiting on your answer at a glance.
- The chat cursor no longer flickers in Alacritty.

## v0.27.0 - 2026-09-04

- Attached sessions get a real tab bar, so switching between them is one keystroke.
- Favorites can open as panes inside CST instead of as separate terminal tabs.
- Ctrl+J no longer submits the prompt by accident.
- A turn's progress no longer gets lost when Copilot reports its session late.
- Lifecycle hooks are given enough time to run on a loaded machine.

## v0.26.0 - 2026-09-01

- Command dialogs only offer what makes sense where you are.

## v0.25.0 - 2026-09-01

- Pane titles show the session name without Copilot's branding taking up the room.
- Copilot's colours follow the CST theme you picked.
- Lifecycle hooks are refreshed automatically after CST updates itself.

## v0.24.0 - 2026-08-28

- Install CST with a single command on Windows or Linux.
- Press the prefix key to get a menu of what it can do, instead of memorising it.
- Update from the shell with cst update, without opening the TUI.
- Session progress is reported by Copilot itself rather than guessed from its output.
- Read a GitHub discussion in the inspector, alongside issues and pull requests.
- A merged pull request is shown as merged rather than just closed.
