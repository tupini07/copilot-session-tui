//! Stands in for the Copilot CLI, so a run never reaches a real model or a real
//! session. The driver copies its own executable into the run's `bin/` under the
//! name `copilot`, and this is what that copy does.

use std::io::Write;
use std::time::{Duration, Instant};

/// CST normally ends its panes, and killing CST takes its pseudo-terminals and
/// so these with it. This is only the backstop for a stub that outlives both.
const LIFETIME: Duration = Duration::from_secs(30 * 60);

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--version") {
        println!("1.0.40");
        return;
    }
    // `copilot --server --stdio`: the Copilot SDK starting the CLI for CST's side
    // questions, such as a topic's emoji. Spoken over the pipes, never a terminal.
    if args.iter().any(|arg| arg == "--server") {
        super::sdk_server::main();
        return;
    }
    // `copilot plugin ...` is CST installing its hook plugin; succeeding quietly
    // is all it needs.
    if args.first().is_some_and(|arg| arg == "plugin") {
        return;
    }

    print!("\x1b[2J\x1b[H");
    println!("Fake Copilot  args: {}", args.join(" "));
    match std::env::current_dir() {
        Ok(dir) => println!("cwd: {}", dir.display()),
        Err(error) => println!("cwd: <{error}>"),
    }
    println!();
    println!("Fake Copilot is idling.");
    println!();
    print!("> ");
    let _ = std::io::stdout().flush();

    // Shown back on screen, so a script can see what CST wrote into the session —
    // a thread wake-up, say — and not only that the session is open.
    //
    // Lines starting with `e2e:` are stage directions for the stub itself, typed by a
    // script, so it can act out what the real Copilot does without a model:
    //   e2e:print <text>        clear the screen and print <text> as is; a literal \n
    //                           starts a new row, as the real Copilot's word-wrap does
    //   e2e:link <target> <text>  clear the screen and print <text> as a hyperlink to
    //                           <target>, which has no spaces
    //   e2e:scrollbar           draw a bar down the last column, where the real Copilot
    //                           has its scrollbar, after whatever the rows hold
    //   e2e:say <text>          write an assistant message to the session's event log
    //   e2e:work <ms> [<text>]  report a turn over OSC progress that ends after <ms>,
    //                           saying <text> while it runs
    //   e2e:ask <ms> <text> | <choice> | <choice>...
    //                    start a turn and, after <ms>, ask the user <text> with those
    //                    choices through the ask_user tool, as the real Copilot's
    //                    event log records it; the turn stays open until e2e:answered
    //   e2e:answered <text>  record the answer to the open question and end the turn
    //   e2e:bell         ring the bell, which is how a turn's end is also reported
    //   e2e:background <shellId> <description>
    //                    record a command left running in the background
    //   e2e:background-done <shellId>   record that command ending
    //   e2e:spawn <seconds>  start a process under a shell, alive about that long
    //   e2e:background-job <seconds> <shellId> <description>
    //                    both at once: the record, and the shell it is about
    let events_path = events_path(&args);
    enable_virtual_terminal_input();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            let line = line.trim_end().to_string();
            // Escape on its own, as CST presses it for the phone's /esc. The console is
            // in line mode, so the byte waits for the next Enter and arrives as a line
            // of its own; a script sends that Enter and looks for this.
            if line == "\x1b" {
                println!("Fake Copilot received: <esc>");
                print!("> ");
                let _ = std::io::stdout().flush();
                continue;
            }
            // While a question is open the stub is the form: arrows move a highlight
            // over the choices and the Other row, text typed on Other is the answer,
            // Enter accepts. The e2e driver and CST both send arrows as escape
            // sequences inside the line, which is all the stub needs to count them.
            if let Some(answer) = answer_form(&line) {
                println!("Fake Copilot answered: {answer}");
                act(&format!("answered {answer}"), events_path.as_deref());
                print!("> ");
                let _ = std::io::stdout().flush();
                continue;
            }
            println!("Fake Copilot received: {line}");
            if let Some(direction) = line.strip_prefix("e2e:") {
                act(direction, events_path.as_deref());
            } else if line.starts_with("A new comment arrived on") {
                // A thread wake-up. The real Copilot reads the thread and works for a
                // while; acting that out is what lets a script see how CST treats the
                // turn's end. Long enough for the script to look away first.
                act("work 3000 Handled the comment.", events_path.as_deref());
            }
            print!("> ");
            let _ = std::io::stdout().flush();
        }
    });

    let started = Instant::now();
    while started.elapsed() < LIFETIME {
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// The first offered emoji not listed as taken, from CST's prompt: the offered ones
/// follow the line ending in "the title:", the taken ones the line ending in "fits:".
pub(crate) fn choose_emoji(prompt: &str) -> String {
    let list_after = |marker: &str| -> Vec<String> {
        prompt
            .split_inclusive('\n')
            .skip_while(|line| !line.trim_end().ends_with(marker))
            .nth(1)
            .map(|line| line.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default()
    };
    let offered = list_after("the title:");
    let taken = list_after("fits:");
    offered
        .into_iter()
        .find(|emoji| !taken.contains(emoji))
        .unwrap_or_else(|| "🚀".to_string())
}

/// Where the real Copilot would write this session's events: under `COPILOT_HOME`,
/// in the folder named by the `--resume=<id>` CST passes.
fn events_path(args: &[String]) -> Option<std::path::PathBuf> {
    let home = std::env::var_os("COPILOT_HOME")?;
    let id = args.iter().find_map(|arg| {
        arg.strip_prefix("--resume=")
            .or_else(|| arg.strip_prefix("--session-id="))
    })?;
    Some(
        std::path::PathBuf::from(home)
            .join("session-state")
            .join(id)
            .join("events.jsonl"),
    )
}

fn now_stamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn append_event(path: &std::path::Path, record: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{record}");
    }
}

fn act(direction: &str, events_path: Option<&std::path::Path>) {
    let (verb, rest) = direction.split_once(' ').unwrap_or((direction, ""));
    match verb {
        "print" => {
            // The real Copilot word-wraps what it prints, writing each row on its own
            // and dropping the space it broke at. A script lays those rows out itself
            // with a literal `\n`, which is the one thing typing a line cannot do. The
            // screen is cleared first: the typed direction was echoed above with the
            // `\n` in it, and a script's `click_on` must not land on that instead.
            print!("\x1b[2J\x1b[H");
            for row in rest.split("\\n") {
                print!("{row}\r\n");
            }
            let _ = std::io::stdout().flush();
        }
        "link" => {
            // A hyperlink as the real Copilot draws a markdown link: the text on screen,
            // the target carried beside it, passed on exactly as the model wrote it.
            let (target, text) = rest.split_once(' ').unwrap_or((rest, rest));
            print!("\x1b[2J\x1b[H\x1b]8;;{target}\x1b\\{text}\x1b]8;;\x1b\\\r\n");
            let _ = std::io::stdout().flush();
        }
        "scrollbar" => {
            // The real Copilot's scrollbar is a column of heavy bars against the right
            // edge, so a row that runs to the edge has one after its last word. The
            // stub does not know how wide it is; a column past any pane is clamped to
            // the last one, and the same goes for the rows.
            print!("\x1b7");
            for row in 1..=80 {
                print!("\x1b[{row};999H\u{2503}");
            }
            print!("\x1b8");
            let _ = std::io::stdout().flush();
        }
        "say" => {
            let Some(path) = events_path else { return };
            // A script types one line; a literal `\n` in it is a line break in what the
            // session said, which is how a table or a list gets into a message.
            let said = rest.replace("\\n", "\n");
            let record = format!(
                r#"{{"type":"assistant.message","timestamp":"{}","data":{{"content":{}}}}}"#,
                now_stamp(),
                crate::telegram_stub::json_string(&said)
            );
            append_event(path, &record);
        }
        "work" => {
            let (millis, said) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
            let millis: u64 = millis.parse().unwrap_or(1000);
            // Indeterminate progress, then clear: the shape of a turn as Copilot
            // reports it to the terminal. Anything said is written while the turn is
            // running, which is when the real Copilot writes its messages. The turn's
            // start goes into the log as the real Copilot's does, with a timestamp, which
            // is how CST tells from the folder alone that this session is busy.
            print!("\x1b]9;4;3;0\x1b\\");
            let _ = std::io::stdout().flush();
            if let Some(path) = events_path {
                append_event(
                    path,
                    &format!(
                        r#"{{"type":"assistant.turn_start","timestamp":"{}","data":{{}}}}"#,
                        now_stamp()
                    ),
                );
            }
            std::thread::sleep(Duration::from_millis(millis));
            if !said.is_empty() {
                act(&format!("say {said}"), events_path);
            }
            print!("\x1b]9;4;0;0\x1b\\");
            println!("Fake Copilot finished a turn.");
            let _ = std::io::stdout().flush();
        }
        "ask" => {
            let (millis, spec) = rest.trim().split_once(' ').unwrap_or(("0", rest.trim()));
            let millis: u64 = millis.parse().unwrap_or(0);
            let mut parts = spec.split('|').map(str::trim);
            let text = parts.next().unwrap_or("");
            let choices: Vec<String> = parts
                .filter(|choice| !choice.is_empty())
                .map(crate::telegram_stub::json_string)
                .collect();
            // The turn is open while the question is: the real Copilot asks from
            // inside a tool call, so progress stays on until the answer arrives.
            print!("\x1b]9;4;3;0\x1b\\");
            let _ = std::io::stdout().flush();
            std::thread::sleep(Duration::from_millis(millis));
            let Some(path) = events_path else { return };
            let number = ASKED.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let id = format!("call_e2e_question_{number}");
            let record = format!(
                r#"{{"type":"tool.execution_start","data":{{"toolCallId":"{id}","toolName":"ask_user","arguments":{{"message":{},"requestedSchema":{{"properties":{{"answer":{{"type":"string","title":"Your answer","enum":[{}]}}}}}}}}}}}}"#,
                crate::telegram_stub::json_string(text),
                choices.join(",")
            );
            if let Ok(mut open) = OPEN_QUESTION.lock() {
                *open = Some((
                    id,
                    spec.split('|')
                        .skip(1)
                        .map(str::trim)
                        .filter(|choice| !choice.is_empty())
                        .map(str::to_string)
                        .collect(),
                ));
            }
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(file, "{record}");
            }
            println!("Fake Copilot asked: {text}");
            let _ = std::io::stdout().flush();
        }
        "answered" => {
            if let Some(path) = events_path {
                let id = question_id();
                if let Ok(mut open) = OPEN_QUESTION.lock() {
                    *open = None;
                }
                let record = format!(
                    r#"{{"type":"tool.execution_complete","data":{{"toolCallId":"{id}","result":{{"content":{}}}}}}}"#,
                    crate::telegram_stub::json_string(&format!("User responded: {}", rest.trim()))
                );
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = writeln!(file, "{record}");
                }
            }
            print!("\x1b]9;4;0;0\x1b\\");
            println!("Fake Copilot finished a turn.");
            let _ = std::io::stdout().flush();
        }
        "background" | "background-job" => {
            // A command left running, as the real Copilot's log records it: the call
            // with its description, then the result naming the shell it runs under.
            // As a job it also has the shell, started between the two records as the
            // real one is, so the system lists a process for the same piece of work.
            let (seconds, rest) = match verb {
                "background-job" => {
                    let (seconds, rest) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
                    (seconds.parse::<u64>().ok(), rest)
                }
                _ => (None, rest),
            };
            let (shell, description) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
            let Some(path) = events_path else { return };
            let number = ASKED.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let id = format!("call_e2e_background_{number}");
            append_event(
                path,
                &format!(
                    r#"{{"type":"tool.execution_start","data":{{"toolCallId":"{id}","toolName":"powershell","arguments":{{"command":"e2e","description":{},"shellId":"{shell}","mode":"async","detach":true}}}},"timestamp":"{}"}}"#,
                    crate::telegram_stub::json_string(description),
                    now_stamp()
                ),
            );
            if let Some(seconds) = seconds {
                if let Err(error) = spawn_under_a_shell(seconds) {
                    println!("Fake Copilot could not start a process: {error}");
                }
            }
            append_event(
                path,
                &format!(
                    r#"{{"type":"tool.execution_complete","data":{{"toolCallId":"{id}","success":true,"result":{{"content":"<command started in detached background with shellId: {shell}>"}}}},"timestamp":"{}"}}"#,
                    now_stamp()
                ),
            );
            println!("Fake Copilot left a command running: {shell}");
            let _ = std::io::stdout().flush();
        }
        "background-done" => {
            let shell = rest.trim();
            let Some(path) = events_path else { return };
            append_event(
                path,
                &format!(
                    r#"{{"type":"system.notification","data":{{"content":"Detached shell (shellId: {shell}) has completed.","kind":{{"type":"shell_detached_completed","shellId":"{shell}","description":"e2e"}}}},"timestamp":"{}"}}"#,
                    now_stamp()
                ),
            );
            println!("Fake Copilot's command ended: {shell}");
            let _ = std::io::stdout().flush();
        }
        "spawn" => {
            // A process under one of the session's shells, alive for about <seconds>:
            // what a command the model ran looks like to the system. `ping` and `sleep`
            // are the two things sure to be there.
            let seconds: u64 = rest.trim().parse().unwrap_or(10);
            match spawn_under_a_shell(seconds) {
                Ok(_) => println!("Fake Copilot started a process."),
                Err(error) => println!("Fake Copilot could not start a process: {error}"),
            }
            let _ = std::io::stdout().flush();
        }
        "colors" => {
            colour_card(rest.trim() == "light");
        }
        "bell" => {
            print!("\x07");
            let _ = std::io::stdout().flush();
        }
        _ => {}
    }
}

fn spawn_under_a_shell(seconds: u64) -> std::io::Result<std::process::Child> {
    if cfg!(windows) {
        std::process::Command::new("cmd")
            .args(["/c", &format!("ping -n {} 127.0.0.1 >nul", seconds + 1)])
            .stdin(std::process::Stdio::null())
            .spawn()
    } else {
        std::process::Command::new("sh")
            .args(["-c", &format!("sleep {seconds}; true")])
            .stdin(std::process::Stdio::null())
            .spawn()
    }
}

/// Paint what the real Copilot paints, for looking at a CST theme.
///
/// The real one uses fixed colours of its own, one set when the terminal says it is
/// dark and another when it says light, and next to nothing from the terminal's
/// palette. These are those colours, laid out as its screen is: a prompt in a filled box with half-block edges, an answer with inline
/// code, a link, secondary text and a code block. Above them, the sixteen palette
/// colours and the grey ramp, for a program that does use the palette.
///
/// The fills, text and secondary greys, the link and the accent fill were read off
/// the real screen (1.0.114). The light border and the light `+105` green were not
/// on that screen and are Primer's published light values, which the rest match.
fn colour_card(light: bool) {
    let fg = |hex: u32| {
        format!(
            "\x1b[38;2;{};{};{}m",
            (hex >> 16) & 0xff,
            (hex >> 8) & 0xff,
            hex & 0xff
        )
    };
    let bg = |hex: u32| {
        format!(
            "\x1b[48;2;{};{};{}m",
            (hex >> 16) & 0xff,
            (hex >> 8) & 0xff,
            hex & 0xff
        )
    };
    const RESET: &str = "\x1b[0m";
    // panel, raised panel, border, text, bright text, muted, link, accent fill,
    // string, keyword, added, bullet
    let (panel, raised, border, text, bright, muted, link, fill, string, keyword, added, bullet) =
        if light {
            (
                0xe8e9eb, 0xe8e9eb, 0xd1d9e0, 0x1f2328, 0x1f2328, 0x59636e, 0x0969da, 0x0969da,
                0x0a3069, 0xcf222e, 0x1a7f37, 0x8534f3,
            )
        } else {
            (
                0x141b22, 0x262c36, 0x3d444d, 0xd3d9df, 0xf0f6fc, 0x9198a1, 0x4493f8, 0x0969da,
                0xa5d6ff, 0xff7b72, 0x5fed83, 0x8534f3,
            )
        };
    let mut out = String::from("\x1b[2J\x1b[H");
    out.push_str("Colour card: default text, then the palette as text and as fills\r\n");
    for index in 0..16 {
        out.push_str(&format!("\x1b[38;5;{index}m {index:>2} "));
    }
    out.push_str(RESET);
    out.push_str("\r\n");
    for index in 0..16 {
        out.push_str(&format!("\x1b[48;5;{index}m {index:>2} "));
    }
    out.push_str(RESET);
    out.push_str("\r\n\x1b[1mbold\x1b[0m \x1b[2mdim\x1b[0m \x1b[3mitalic\x1b[0m \x1b[4munderline\x1b[0m \x1b[7mreverse\x1b[0m  greys ");
    for index in 232..=255 {
        out.push_str(&format!("\x1b[48;5;{index}m  "));
    }
    out.push_str(RESET);
    out.push_str("\r\n\r\n");

    let width = 76;
    out.push_str(&format!(
        " {}{}{RESET}\r\n",
        fg(panel),
        "\u{2584}".repeat(width)
    ));
    let prompt = "  \u{276f} a prompt the user typed, in the filled box";
    out.push_str(&format!(
        " {}{}{prompt}{}{}{}15:30  {RESET}\r\n",
        bg(panel),
        fg(text),
        " ".repeat(width - prompt.chars().count() - 7),
        fg(muted),
        bg(panel),
    ));
    out.push_str(&format!(
        " {}{}{RESET}\r\n",
        fg(panel),
        "\u{2580}".repeat(width)
    ));
    out.push_str(&format!(
        " {}\u{25cf}{RESET} {}Use {}{} print() {RESET}{} to show it, as in {}\x1b[4mthis example{RESET}{}.{RESET}\r\n",
        fg(bullet),
        fg(text),
        bg(raised),
        fg(bright),
        fg(text),
        fg(link),
        fg(text),
    ));
    out.push_str(&format!(
        "   {}2 reads \u{b7} 1 search{RESET}   {}{} Current {RESET} {}{} Sessions {RESET}\r\n",
        fg(muted),
        bg(fill),
        fg(0xffffff),
        bg(panel),
        fg(text),
    ));
    out.push_str(&format!(
        "   {}greeting{RESET} {}={RESET} {}\"Hello!\"{RESET}   {}# a comment{RESET}\r\n",
        fg(text),
        fg(keyword),
        fg(string),
        fg(muted),
    ));
    out.push_str(&format!(
        "   {}Created{RESET} {}report.py{RESET} {}+105{RESET}\r\n",
        fg(muted),
        fg(text),
        fg(added),
    ));
    out.push_str(&format!(
        " {}{}{RESET}\r\n",
        fg(border),
        "\u{2500}".repeat(width)
    ));
    out.push_str("> ");
    print!("{out}");
    let _ = std::io::stdout().flush();
}

/// The question that is open, if one is: its tool call id and its choices. Set by
/// `e2e:ask`, cleared by the answer. Every question gets a new id, because CST's
/// lifecycle monitor ignores a start record whose id it has already seen.
static OPEN_QUESTION: std::sync::Mutex<Option<(String, Vec<String>)>> = std::sync::Mutex::new(None);
static ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The id of the question that is open, or of the last one asked.
fn question_id() -> String {
    if let Some((id, _)) = OPEN_QUESTION.lock().ok().and_then(|open| open.clone()) {
        return id;
    }
    format!(
        "call_e2e_question_{}",
        ASKED.load(std::sync::atomic::Ordering::SeqCst)
    )
}

/// Make arrow keys arrive on stdin as escape sequences.
///
/// Under ConPTY a console reader gets arrows as key events and sees nothing on stdin
/// unless it asks for virtual-terminal input, which Node (and so the real Copilot)
/// does. Without this the form's highlight never moved and every answer was the first
/// choice. Elsewhere the pty delivers the bytes as they are.
#[cfg(windows)]
fn enable_virtual_terminal_input() {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut c_void, mode: u32) -> i32;
    }
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
    // SAFETY: plain Win32 calls on the process's own standard input handle.
    unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE);
        let mut mode = 0u32;
        if GetConsoleMode(handle, &mut mode) != 0 {
            SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_INPUT);
        }
    }
}

#[cfg(not(windows))]
fn enable_virtual_terminal_input() {}

/// Play the form for one line of input: arrows move the highlight from the first row,
/// text typed while the Other row is highlighted is the answer, Enter (the line's end)
/// accepts. Returns what the real Copilot would record, or `None` when no question is
/// open.
fn answer_form(line: &str) -> Option<String> {
    let (_, choices) = OPEN_QUESTION.lock().ok()?.clone()?;
    let mut highlight = 0usize;
    let mut typed = String::new();
    let mut rest = line;
    while !rest.is_empty() {
        if let Some(after) = rest
            .strip_prefix("\x1b[A")
            .or_else(|| rest.strip_prefix("\x1bOA"))
        {
            highlight = highlight.saturating_sub(1);
            rest = after;
        } else if let Some(after) = rest
            .strip_prefix("\x1b[B")
            .or_else(|| rest.strip_prefix("\x1bOB"))
        {
            highlight = (highlight + 1).min(choices.len());
            rest = after;
        } else {
            let mut characters = rest.chars();
            let character = characters.next()?;
            if highlight == choices.len() && !character.is_control() {
                typed.push(character);
            }
            rest = characters.as_str();
        }
    }
    let answer = if highlight == choices.len() {
        typed.trim().to_string()
    } else {
        choices[highlight].clone()
    };
    if answer.is_empty() {
        // Enter on the Other row with nothing typed: the real form refuses it.
        return None;
    }
    *OPEN_QUESTION.lock().ok()? = None;
    Some(answer)
}
