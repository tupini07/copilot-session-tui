//! What a link in a pane may do when clicked.
//!
//! A link's target is written by the child — which for a Copilot pane means by an agent,
//! from text it may have read anywhere, including a stranger's GitHub comment. So the
//! question here is not only "how do I open this" but "what may a click do at all".
//!
//! Web links are not opened here. They are drawn as real hyperlinks (see
//! [`crate::ui::hyperlinks`]) and the terminal opens them, on the machine the user is
//! sitting at — the only way that works when CST runs on a remote host over SSH. CST must
//! not open them as well: Windows Terminal opens a hyperlink *and* forwards the same click
//! to the program underneath, so doing both gives every click two browser tabs.
//!
//! A file link is CST's to handle, and it never launches the file: it opens the folder with
//! the file selected. That keeps a link to an `.exe` or a `.ps1` from running anything. It
//! is never handed to the terminal, which would open it with whatever the file type
//! launches.
//!
//! The one exception is an HTML page, which opens in the browser. Agents write reports and
//! previews as `.html` and link to them, and revealing those only made the user
//! double-click the file CST had just selected. A page runs inside the browser's sandbox,
//! the same place a web link already lands, so opening one gives an agent nothing a web
//! link does not. The test is the exact extension, so `.hta` — which Windows runs as a
//! program — is still only revealed.
//!
//! Every other scheme is refused outright — `ms-settings:`, `vscode:` and friends are
//! handlers that act on a click, and nothing an agent printed should be able to reach them.
//!
//! Inside WSL the desktop is Windows, and both halves of a file link have to cross over.
//! A session there writes a page into the Windows temp folder and links to it as
//! `file:///C:/Users/...`, which names nothing on the Linux side until the drive is read
//! as the folder WSL mounts it at. And there is usually no `xdg-open` to hand anything to,
//! so what opens a page or shows a folder is Windows' own Explorer, given the path in the
//! form Windows writes it.
//!
//! Nothing here goes through a shell. The one place Windows forces a hand-built command line
//! — Explorer's `/select,` — is guarded by refusing any path containing a quote.

// Under test nothing is launched — `App::open_link` records the target instead — so the
// launching half of this module is unused there. Same arrangement as `notifications`.
#![cfg_attr(test, allow(dead_code))]

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// What a link may be opened as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// An `http` or `https` address, drawn as a hyperlink for the terminal to open.
    Web(String),
    /// A file or folder, revealed in the file manager — or, for an HTML page, opened in
    /// the browser. Never otherwise launched.
    File(PathBuf),
}

/// Decide what a link's target is, or refuse it.
pub fn classify(raw: &str) -> Option<Target> {
    classify_on(raw, wsl_drives())
}

/// The folder WSL mounts the Windows drives under, with its closing slash, when CST is
/// running inside WSL; `None` anywhere else.
///
/// Read once: links are classified while a pane is drawn, far too often to look again.
pub fn wsl_drives() -> Option<&'static str> {
    static DRIVES: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    DRIVES
        .get_or_init(|| {
            // Under test nothing depends on where the tests happen to be run.
            if cfg!(test) || !running_in_wsl(|name| std::env::var_os(name).is_some()) {
                return None;
            }
            let settings = std::fs::read_to_string("/etc/wsl.conf").unwrap_or_default();
            Some(drives_folder(&settings))
        })
        .as_deref()
}

/// WSL sets these for everything it starts. Takes a lookup for the same reason
/// [`running_over_ssh`] does.
pub fn running_in_wsl(is_set: impl Fn(&str) -> bool) -> bool {
    cfg!(target_os = "linux") && ["WSL_DISTRO_NAME", "WSL_INTEROP"].into_iter().any(is_set)
}

/// Where `/etc/wsl.conf` says the drives are mounted: `root` under `[automount]`, and
/// `/mnt/` when it does not say.
fn drives_folder(settings: &str) -> String {
    let mut in_automount = false;
    let mut folder = "/mnt/".to_string();
    for line in settings.lines().map(str::trim) {
        if line.starts_with('[') {
            in_automount = line.eq_ignore_ascii_case("[automount]");
        } else if in_automount {
            if let Some((key, value)) = line.split_once('=') {
                let value = value.trim().trim_matches('"');
                if key.trim().eq_ignore_ascii_case("root") && value.starts_with('/') {
                    folder = value.to_string();
                }
            }
        }
    }
    if !folder.ends_with('/') {
        folder.push('/');
    }
    folder
}

/// The drive letter and the rest of a path written the Windows way: `C:/x`, `C:\x`, or
/// `/C:/x` as it comes out of a `file:` URL. The rest keeps its leading separator.
///
/// One letter, a colon and a separator, and nothing else: any other colon is a scheme,
/// and a scheme has to go on being refused.
fn windows_drive_path(text: &str) -> Option<(char, &str)> {
    let text = text.strip_prefix('/').unwrap_or(text);
    let mut chars = text.chars();
    let drive = chars.next().filter(char::is_ascii_alphabetic)?;
    let rest = chars.as_str().strip_prefix(':')?;
    (rest.starts_with('/') || rest.starts_with('\\')).then_some((drive, rest))
}

/// [`classify`], given where WSL mounts the Windows drives if CST is running in it.
fn classify_on(raw: &str, wsl_drives: Option<&str>) -> Option<Target> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        // A well-formed URL has any space or quote percent-encoded. One that does not is
        // either malformed or trying to smuggle something into a command line.
        if raw.chars().any(|c| c.is_whitespace() || c == '"') {
            return None;
        }
        return Some(Target::Web(raw.to_string()));
    }
    if let Some(drives) = wsl_drives {
        let named = if lower.starts_with("file:") {
            let (authority, path) = file_url_parts(&raw["file:".len()..])?;
            is_this_machine(authority).then_some(path)
        } else {
            Some(raw.to_string())
        };
        if let Some((drive, rest)) = named.as_deref().and_then(windows_drive_path) {
            let path = format!(
                "{drives}{}{}",
                drive.to_ascii_lowercase(),
                rest.replace('\\', "/")
            );
            return (!path.contains('"')).then(|| Target::File(PathBuf::from(path)));
        }
    }
    let path = if lower.starts_with("file:") {
        file_url_path(&raw["file:".len()..])?
    } else {
        // A bare path as the target is still an explicit link, just without a scheme.
        PathBuf::from(raw)
    };
    (path.is_absolute() && !path.as_os_str().to_string_lossy().contains('"'))
        .then_some(Target::File(path))
}

/// The file a relative link names, taken from the folder its session works in.
///
/// A model that has just written `Mossglass.pdf` links to it as `[PDF](Mossglass.pdf)`,
/// and Copilot passes that target on untouched. It names a file as surely as a full path
/// does, only from the session's folder, which CST knows. Refusing it left the user with
/// "CST only follows web links and local files" under a link to a local file.
///
/// Anything with a colon is left to [`classify`]: that is a scheme or a drive, and a
/// scheme must go on being refused rather than be read as an odd file name. What comes
/// out is a full path that goes through `classify` like any other, so it is revealed and
/// never launched, exactly as if the model had written the path out.
pub fn relative_file_link(raw: &str, folder: &Path) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c == '"') || !folder.is_absolute() {
        return None;
    }
    let scheme = raw.get(.."file:".len());
    let (rest, was_url) = match scheme {
        Some(scheme) if scheme.eq_ignore_ascii_case("file:") => (&raw["file:".len()..], true),
        _ => (raw, false),
    };
    if rest.is_empty() || rest.contains(':') || rest.starts_with(['/', '\\']) {
        return None;
    }
    let decoded = percent_decode(rest);
    let named = if was_url {
        // A URL is percent-encoded by definition.
        under(folder, decoded.as_deref()?)
    } else {
        // A bare target is usually the name as it is, but a markdown link to a name with
        // a space in it is written `My%20Deck.pdf`. Whichever names a file wins, and the
        // name as written when neither does.
        let literal = under(folder, rest)?;
        match decoded
            .as_deref()
            .and_then(|decoded| under(folder, decoded))
        {
            Some(decoded) if !literal.exists() && decoded.exists() => Some(decoded),
            _ => Some(literal),
        }
    };
    named.filter(|path| path != folder)
}

/// `relative` joined onto `folder`, with `.` and `..` worked out rather than left in:
/// Explorer is handed this path to select, and does not follow them.
fn under(folder: &Path, relative: &str) -> Option<PathBuf> {
    use std::path::Component;
    let mut path = folder.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(name) => path.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                if !path.pop() {
                    return None;
                }
            }
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    Some(path)
}

/// Turn the part of a `file:` URL after the scheme into a local path.
fn file_url_path(rest: &str) -> Option<PathBuf> {
    let (authority, path) = file_url_parts(rest)?;
    let local = is_this_machine(authority);

    if cfg!(windows) {
        let path = path.replace('/', "\\");
        if !local {
            // file://server/share/x is a UNC path.
            return Some(PathBuf::from(format!("\\\\{authority}{path}")));
        }
        // file:///C:/x arrives as \C:\x; the drive letter is the real start.
        let bytes = path.as_bytes();
        if bytes.len() >= 3 && bytes[0] == b'\\' && bytes[2] == b':' {
            return Some(PathBuf::from(&path[1..]));
        }
        Some(PathBuf::from(path))
    } else {
        local.then(|| PathBuf::from(path))
    }
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Whether this process was started inside an SSH session.
///
/// The machine a `file:` URL names, and the path on it with its escapes undone.
fn file_url_parts(rest: &str) -> Option<(&str, String)> {
    let (authority, path) = match rest.strip_prefix("//") {
        Some(after) => match after.find('/') {
            Some(slash) => (&after[..slash], &after[slash..]),
            None => (after, ""),
        },
        None => ("", rest),
    };
    Some((authority, percent_decode(path)?))
}

fn is_this_machine(authority: &str) -> bool {
    authority.is_empty() || authority.eq_ignore_ascii_case("localhost")
}

/// OpenSSH sets these for the remote shell on Linux and on Windows, and anything started
/// from it — tmux included — inherits them. Takes a lookup rather than reading the
/// environment itself so tests do not depend on how they were launched.
pub fn running_over_ssh(is_set: impl Fn(&str) -> bool) -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(is_set)
}

/// Whether a file link may be opened in the browser rather than revealed.
pub fn is_web_page(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
        })
}

/// Whether a file link is a picture, which opens in the image viewer rather than being
/// revealed.
///
/// Exact extensions only, as for pages: `.svg` is left out because it opens in a browser
/// and can carry script, and anything with a second extension after the picture's is
/// whatever that second one says it is.
pub fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["png", "jpg", "jpeg", "gif", "webp", "bmp"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

/// Whether this file link opens in its own viewer — an existing page or picture, not a
/// folder that happens to be called `x.html`, which a browser would only list.
fn opens_in_browser(path: &Path) -> bool {
    (is_web_page(path) || is_image(path)) && path.is_file()
}

/// Open a file link: an HTML page in the browser, a picture in the image viewer,
/// anything else revealed in its folder.
pub fn open_file(path: &Path) -> Result<()> {
    if opens_in_browser(path) {
        open_with_default_app(path)
    } else {
        reveal(path)
    }
}

/// Open a file with whatever its type is associated with.
///
/// Only ever called for an HTML page; the association is the user's browser unless they
/// chose otherwise, and what they chose is what they expect a page to open in.
///
/// Not through Explorer, as revealing is: Explorer splits its command line on commas even
/// inside quotes, so a page under `a b,c\` silently never opened. `ShellExecuteW` takes the
/// path as a string with nothing to parse. It does block until the handler has started.
#[cfg(windows)]
fn open_with_default_app(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let wide = |text: &std::ffi::OsStr| -> Vec<u16> { text.encode_wide().chain([0]).collect() };
    let verb = wide("open".as_ref());
    let file = wide(path.as_os_str());
    // A handler may be a COM shell extension, which needs COM set up on the calling thread.
    // A thread of its own keeps that from changing the UI thread's apartment under
    // anything else that uses COM there, like the clipboard.
    let result = std::thread::spawn(move || unsafe {
        let initialized = CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let instance = ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
        if initialized >= 0 {
            CoUninitialize();
        }
        // Anything above 32 is success; at or below it is an error code.
        instance as isize
    })
    .join()
    .map_err(|_| anyhow::anyhow!("Could not open the browser"))?;
    if result <= 32 {
        bail!("Could not open the browser (error {result})");
    }
    Ok(())
}

/// Open a file with whatever its type is associated with. See the Windows version.
#[cfg(not(windows))]
fn open_with_default_app(path: &Path) -> Result<()> {
    if wsl_drives().is_some() {
        return explorer_from_wsl(&[], path);
    }
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(program)
        .arg(path)
        .spawn()
        .context("Could not open the browser")?;
    Ok(())
}

/// Show a file selected in its folder, without ever launching it.
pub fn reveal(path: &Path) -> Result<()> {
    if !path.exists() {
        match path.parent().filter(|parent| parent.is_dir()) {
            // The file is gone but its folder is not: showing the folder is still the
            // most useful thing a click can do.
            Some(parent) => return open_folder(parent),
            None => bail!("{} does not exist", path.display()),
        }
    }
    select_in_folder(path)
}

#[cfg(windows)]
fn select_in_folder(path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    // Explorer parses its own command line and only understands `/select,"path"` in
    // exactly that shape, which the standard argument quoting does not produce. The path
    // was checked for quotes when it was classified, so it cannot break out of them.
    Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn()
        .context("Could not open Explorer")?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn select_in_folder(path: &Path) -> Result<()> {
    Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn()
        .context("Could not open Finder")?;
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn select_in_folder(path: &Path) -> Result<()> {
    if wsl_drives().is_some() {
        // Its own argument, and not joined to the path as Explorer is given it on
        // Windows: WSL quotes an argument holding a space, and Explorer does not
        // know a quoted `/select,path`. Tried both ways from a real WSL.
        return explorer_from_wsl(&["/select,"], path);
    }
    // There is no portable way to select a file, so show the folder it lives in.
    let folder = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    open_folder(folder)
}

/// Hand a path to Windows' Explorer from inside WSL, written the way Windows writes it.
///
/// `wslpath` does the writing, so a file on the Linux side comes out as the network
/// path Windows reaches it by. Both programs are run directly with the path as an
/// argument; nothing is put together for a shell to read.
#[cfg(not(windows))]
fn explorer_from_wsl(before: &[&str], path: &Path) -> Result<()> {
    let written = Command::new("wslpath")
        .arg("-w")
        .arg(path)
        .output()
        .context("Could not run wslpath")?;
    let windows_path = String::from_utf8_lossy(&written.stdout).trim().to_string();
    if !written.status.success() || windows_path.is_empty() {
        bail!("{} has no path Windows can open", path.display());
    }
    // Explorer splits what it is given at commas, quoted or not, and then shows
    // some other folder. Tried from a real WSL in every form; none got through.
    if windows_path.contains(',') {
        // The name alone: the status line has no room for the folders before it.
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        bail!("Explorer cannot take a path with a comma in it: {name}");
    }
    let run = |program: &str| {
        Command::new(program)
            .args(before)
            .arg(&windows_path)
            .spawn()
    };
    // Normally on the path WSL adds; a setup that leaves Windows' folders off it still
    // has the drive mounted.
    let by_drive = format!("{}c/Windows/explorer.exe", wsl_drives().unwrap_or("/mnt/"));
    run("explorer.exe")
        .or_else(|_| run(&by_drive))
        .context("Could not start Windows Explorer from WSL")?;
    Ok(())
}

fn open_folder(folder: &Path) -> Result<()> {
    #[cfg(not(windows))]
    if wsl_drives().is_some() {
        return explorer_from_wsl(&[], folder);
    }
    let program = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(program)
        .arg(folder)
        .spawn()
        .with_context(|| format!("Could not open {}", folder.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_links_are_followed() {
        assert_eq!(
            classify("https://example.com/a?b=1&c=2"),
            Some(Target::Web("https://example.com/a?b=1&c=2".into()))
        );
        assert!(matches!(
            classify("HTTP://example.com"),
            Some(Target::Web(_))
        ));
    }

    #[test]
    fn a_scheme_that_acts_on_a_click_is_refused() {
        // Each of these is a handler that does something when invoked. Nothing an agent
        // printed should be able to reach one.
        for raw in [
            "javascript:alert(1)",
            "ms-settings:privacy",
            "vscode://file/c:/x",
            "cmd:/c calc",
            "mailto:someone@example.com",
        ] {
            assert_eq!(classify(raw), None, "{raw} must not be opened");
        }
    }

    #[test]
    fn a_url_that_could_escape_its_argument_is_refused() {
        assert_eq!(classify("https://example.com/\" & calc"), None);
        assert_eq!(classify("https://example.com/a b"), None);
        assert_eq!(classify("https://example.com/\u{7}"), None);
    }

    fn file_on_wsl(raw: &str) -> Option<String> {
        match classify_on(raw, Some("/mnt/"))? {
            Target::File(path) => Some(path.to_string_lossy().into_owned()),
            Target::Web(_) => None,
        }
    }

    #[test]
    fn inside_wsl_a_link_to_a_windows_drive_names_the_file_where_the_drive_is_mounted() {
        // Seen live: a session in WSL wrote its page to the Windows temp folder and
        // linked to it, and the click said "/C:/Users/... does not exist".
        assert_eq!(
            file_on_wsl("file:///C:/Users/ANDREA~1/AppData/Local/Temp/Contest-e5cca6a6.html")
                .as_deref(),
            Some("/mnt/c/Users/ANDREA~1/AppData/Local/Temp/Contest-e5cca6a6.html")
        );
        assert_eq!(
            file_on_wsl("file:///D:/my%20reports/a.html").as_deref(),
            Some("/mnt/d/my reports/a.html")
        );
        // Written out bare, either way round.
        assert_eq!(
            file_on_wsl(r"C:\Users\me\a.html").as_deref(),
            Some("/mnt/c/Users/me/a.html")
        );
        assert_eq!(
            file_on_wsl("c:/Users/me/a.html").as_deref(),
            Some("/mnt/c/Users/me/a.html")
        );
        // Where the drives are mounted is the user's to change.
        assert_eq!(
            classify_on("file:///C:/a.html", Some("/win/")),
            Some(Target::File(PathBuf::from("/win/c/a.html")))
        );
    }

    #[test]
    fn inside_wsl_only_a_drive_letter_is_read_as_a_drive_and_a_scheme_is_still_refused() {
        for refused in [
            "ms-settings:privacy",
            "vscode://file/C:/x",
            "cmd:/c/calc",
            "C:relative.html",
            "C:",
            "file:///C:/a\"b.html",
        ] {
            assert_eq!(classify_on(refused, Some("/mnt/")), None, "{refused}");
        }
        // A drive on some other machine is not one mounted here.
        assert!(
            file_on_wsl("file://server/C:/x.html").is_none_or(|path| !path.starts_with("/mnt/"))
        );
        assert!(matches!(
            classify_on("https://example.com/C:/x", Some("/mnt/")),
            Some(Target::Web(_))
        ));
    }

    #[test]
    fn outside_wsl_a_link_to_a_windows_drive_means_what_it_always_did() {
        assert_eq!(
            classify_on("file:///C:/a.html", None),
            classify("file:///C:/a.html")
        );
    }

    #[test]
    fn the_folder_the_drives_are_mounted_under_is_read_from_wsls_settings() {
        assert_eq!(drives_folder(""), "/mnt/");
        assert_eq!(drives_folder("[boot]\nsystemd=true\n"), "/mnt/");
        assert_eq!(drives_folder("[automount]\nroot = /win\n"), "/win/");
        assert_eq!(drives_folder("[automount]\nroot=\"/\"\n"), "/");
        // The same key under another heading is somebody else's setting.
        assert_eq!(drives_folder("[user]\nroot = /home\n"), "/mnt/");
    }

    #[test]
    fn wsl_is_told_by_what_it_sets_for_everything_it_starts() {
        assert!(!running_in_wsl(|_| false));
        assert_eq!(
            running_in_wsl(|name| name == "WSL_DISTRO_NAME"),
            cfg!(target_os = "linux")
        );
    }

    #[test]
    fn a_relative_path_is_not_a_file_link() {
        assert_eq!(classify("index.html"), None);
        assert_eq!(classify("file:index.html"), None);
    }

    #[test]
    fn a_relative_link_names_a_file_in_the_folder_the_session_works_in() {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path();
        std::fs::create_dir(base.join("out")).unwrap();
        std::fs::write(base.join("out").join("My Deck.pdf"), b"pdf").unwrap();

        // What the model wrote in the report: a bare file name.
        assert_eq!(
            relative_file_link("Mossglass.pdf", base),
            Some(base.join("Mossglass.pdf"))
        );
        assert_eq!(
            relative_file_link("./out/../out/slides.pptx", base),
            Some(base.join("out").join("slides.pptx")),
            "`.` and `..` are worked out, since Explorer is given the result to select"
        );
        assert_eq!(
            relative_file_link("file:out/slides.pptx", base),
            Some(base.join("out").join("slides.pptx"))
        );
        // A space in a markdown link's target is written %20; the file on disk decides.
        assert_eq!(
            relative_file_link("out/My%20Deck.pdf", base),
            Some(base.join("out").join("My Deck.pdf"))
        );
        assert_eq!(
            relative_file_link("out/100%25.pdf", base),
            Some(base.join("out").join("100%25.pdf")),
            "no file by the decoded name, so the name stays as written"
        );
        // And the full path it becomes is a file link like any other.
        let resolved = relative_file_link("Mossglass.pdf", base).unwrap();
        assert_eq!(
            classify(&resolved.to_string_lossy()),
            Some(Target::File(resolved))
        );
    }

    #[test]
    fn a_scheme_or_a_full_path_is_never_read_as_a_relative_file_name() {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path();
        for raw in [
            // Handlers that act on a click: still refused, not looked for as files.
            "ms-settings:privacy",
            "javascript:alert(1)",
            "mailto:someone@example.com",
            "vscode://file/c:/x",
            // The web and full paths are `classify`'s.
            "https://example.com/a.pdf",
            "file:///D:/gallery/index.html",
            r"D:\gallery\index.html",
            "/rooted/a.pdf",
            r"\\server\share\a.pdf",
            // Nothing a command line could be broken out of.
            "a\".pdf",
            "",
            ".",
        ] {
            assert_eq!(relative_file_link(raw, base), None, "{raw}");
        }
        assert_eq!(
            relative_file_link("a.pdf", Path::new("not/a/full/path")),
            None,
            "a folder that is not a full path is no place to look"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_file_url_becomes_the_path_it_names() {
        assert_eq!(
            classify("file:///D:/code/My%20Views/index.html"),
            Some(Target::File(PathBuf::from(r"D:\code\My Views\index.html")))
        );
        assert_eq!(
            classify("file://localhost/C:/x.html"),
            Some(Target::File(PathBuf::from(r"C:\x.html")))
        );
        assert_eq!(
            classify("file://server/share/report.html"),
            Some(Target::File(PathBuf::from(r"\\server\share\report.html")))
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_bare_windows_path_is_a_file_link() {
        // What the agent in the report fell back to printing once clicking failed.
        assert_eq!(
            classify(r"D:\code\VesperPiecewise_20260924\STREET_SCALE_CITY_20260930\index.html"),
            Some(Target::File(PathBuf::from(
                r"D:\code\VesperPiecewise_20260924\STREET_SCALE_CITY_20260930\index.html"
            )))
        );
    }

    #[cfg(windows)]
    #[test]
    fn an_executable_is_still_only_ever_revealed() {
        // Classified as a file like any other, and not a web page — so `open_file` reveals
        // it, the only thing it does with a file that is not one.
        assert_eq!(
            classify("file:///C:/Windows/System32/calc.exe"),
            Some(Target::File(PathBuf::from(r"C:\Windows\System32\calc.exe")))
        );
        assert!(!opens_in_browser(Path::new(
            r"C:\Windows\System32\calc.exe"
        )));
    }

    #[test]
    fn an_html_page_opens_in_the_browser_because_revealing_it_only_added_a_double_click() {
        for name in ["report.html", "index.htm", "PREVIEW.HTML", "My View.Htm"] {
            assert!(is_web_page(Path::new(name)), "{name} should open");
        }
    }

    #[test]
    fn only_the_exact_html_extensions_open_because_anything_else_could_run_as_a_program() {
        // `.hta` is HTML that Windows runs as a trusted application, outside any browser.
        for name in [
            "app.hta",
            "run.exe",
            "script.ps1",
            "shortcut.lnk",
            "page.html.exe",
            "page.xhtml",
            "page.shtml",
            "html",
            ".html",
        ] {
            assert!(
                !is_web_page(Path::new(name)),
                "{name} must only be revealed"
            );
        }
    }

    #[test]
    fn a_picture_opens_in_the_image_viewer_because_revealing_it_only_added_a_double_click() {
        for name in [
            "shot.png",
            "photo.JPG",
            "photo.jpeg",
            "anim.gif",
            "web.webp",
            "old.BMP",
        ] {
            assert!(is_image(Path::new(name)), "{name} should open");
        }
    }

    #[test]
    fn only_the_exact_picture_extensions_open_because_svg_and_disguises_can_run_things() {
        // SVG opens in a browser and may carry script; the rest are not pictures at all,
        // whatever they are called.
        for name in [
            "drawing.svg",
            "shot.png.exe",
            "shot.png.lnk",
            "icon.ico",
            "scan.tiff",
            "png",
            ".png",
        ] {
            assert!(!is_image(Path::new(name)), "{name} must only be revealed");
        }
    }

    #[test]
    fn a_folder_named_like_a_page_is_revealed_because_a_browser_would_only_list_it() {
        let folder = tempfile::Builder::new()
            .suffix(".html")
            .tempdir()
            .expect("temporary folder");
        assert!(!opens_in_browser(folder.path()));

        let page = folder.path().join("report.html");
        std::fs::write(&page, "<p>hi</p>").expect("page");
        assert!(opens_in_browser(&page));
    }

    #[test]
    fn a_missing_page_is_revealed_so_the_click_still_shows_its_folder() {
        let folder = tempfile::tempdir().expect("temporary folder");
        assert!(!opens_in_browser(&folder.path().join("gone.html")));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_file_url_becomes_the_path_it_names() {
        assert_eq!(
            classify("file:///home/me/My%20Views/index.html"),
            Some(Target::File(PathBuf::from("/home/me/My Views/index.html")))
        );
        assert_eq!(classify("file://elsewhere/x.html"), None);
    }

    /// Hands a real file to the real file manager, or a real page to the real browser.
    ///
    /// Everything else here runs with launching compiled out, so this is the only proof the
    /// launches themselves are right — Explorer's `/select,` in particular, which has to be
    /// built by hand. Aim it at a script that leaves a marker behind if it ever runs: the
    /// point of revealing rather than opening is that the marker never appears. Aim it at an
    /// `.html` in a folder whose name has a space and a comma, and the page itself should
    /// open — Explorer could not do that, which is why pages do not go through it.
    #[test]
    #[ignore = "opens a file manager or browser window; run with CST_LINKS_LIVE_FILE=<path>"]
    fn a_file_link_really_opens_a_page_or_reveals_anything_else() {
        let Ok(path) = std::env::var("CST_LINKS_LIVE_FILE") else {
            return;
        };
        let Some(Target::File(path)) = classify(&path) else {
            panic!("{path} is not a file link");
        };
        open_file(&path).expect("the file manager or browser should start");
    }

    #[test]
    fn malformed_percent_escapes_are_refused() {
        assert_eq!(classify("file:///C:/a%2"), None);
        assert_eq!(classify("file:///C:/a%zz"), None);
    }
}
