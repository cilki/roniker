//! Running the user's editor on a document, with the application's language
//! server set up for it.
//!
//! An application that opens its configuration in an editor itself — the
//! `edit` subcommand of [`crate::secret`] — knows which language server the
//! document belongs to: its own `lsp` subcommand. [`Editor::command`] tells
//! the editor so for that one session, without touching the user's own
//! configuration of it:
//!
//! - Helix (`hx`, `helix`) is started in the document's directory, where a
//!   `.helix/languages.toml` names the server for the document.
//! - Neovim (`nvim`) is given a `-c` argument that starts the server on the
//!   document.
//! - Any other editor is run on the document and nothing more.
//!
//! ```no_run
//! # fn main() -> anyhow::Result<()> {
//! # let copy = std::path::Path::new("/run/user/1000/custom-edit/custom.ron");
//! use roniker::editor::{Editor, LanguageServer};
//!
//! // What an editor would be configured to run: `custom lsp`
//! let server = LanguageServer::current_exe("custom-lsp", ["lsp"])?;
//! let status = Editor::from_env().command(copy, &server)?.status()?;
//! # Ok(())
//! # }
//! ```

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context;

/// The editor run when nothing names one.
const DEFAULT_EDITOR: &str = "vi";

/// The language server an editor is told to use: the command the application
/// serves it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageServer {
    name: String,
    command: PathBuf,
    args: Vec<String>,
}

impl LanguageServer {
    /// A server started by running `command` with `args`. `name` is what the
    /// editor calls it.
    pub fn new(
        name: impl Into<String>,
        command: impl Into<PathBuf>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        LanguageServer {
            name: name.into(),
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// A server started by running this very executable with `args`, the ones
    /// of the application's `lsp` subcommand.
    pub fn current_exe(
        name: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> anyhow::Result<Self> {
        let command = std::env::current_exe().context("failed to find the running executable")?;
        Ok(Self::new(name, command, args))
    }
}

/// The editors that can be told about a language server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Helix,
    Neovim,
    Other,
}

/// The user's editor: a command, which may hold arguments of its own
/// (`code --wait`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    command: String,
}

impl Editor {
    /// The editor `command` runs. A blank one is `vi`.
    pub fn new(command: impl Into<String>) -> Self {
        let command = command.into();
        Editor {
            command: match command.trim().is_empty() {
                true => DEFAULT_EDITOR.to_string(),
                false => command,
            },
        }
    }

    /// The editor named by `$VISUAL` or else `$EDITOR`, or `vi`.
    pub fn from_env() -> Self {
        Self::new(
            ["VISUAL", "EDITOR"]
                .into_iter()
                .filter_map(|name| std::env::var(name).ok())
                .find(|editor| !editor.trim().is_empty())
                .unwrap_or_default(),
        )
    }

    /// Which editor the command runs, going by the name of its program.
    fn kind(&self) -> Kind {
        let program = self.command.split_whitespace().next().unwrap_or_default();
        match Path::new(program).file_stem().and_then(OsStr::to_str) {
            Some("hx" | "helix") => Kind::Helix,
            Some("nvim") => Kind::Neovim,
            _ => Kind::Other,
        }
    }

    /// The command that runs the editor on `file`, with `server` as the
    /// file's language server if this is an editor that can be told so.
    ///
    /// `file` belongs in a directory the application made for the session,
    /// like the private one a decrypted document is copied to: Helix reads
    /// its configuration from a `.helix` directory written next to the file,
    /// and is started in that directory to find it. A `.helix/languages.toml`
    /// already there that says something else is left as it is, and Helix is
    /// then run without the server.
    ///
    /// The command is ready to run. The server is started by the editor, so
    /// it inherits whatever environment the command is given.
    pub fn command(&self, file: &Path, server: &LanguageServer) -> anyhow::Result<Command> {
        let file = std::path::absolute(file)
            .with_context(|| format!("failed to resolve {}", file.display()))?;
        let dir = file.parent().unwrap_or(Path::new("/"));

        let mut command = self.shell();
        match self.kind() {
            Kind::Helix => {
                if write_helix_config(dir, &file, server)? {
                    command.current_dir(dir);
                }
            }
            Kind::Neovim => {
                command.arg("-c").arg(neovim_start(dir, server));
            }
            Kind::Other => {}
        }
        command.arg(&file);
        Ok(command)
    }

    /// The editor's command, to add arguments to.
    #[cfg(unix)]
    fn shell(&self) -> Command {
        // Through the shell, since the command may hold arguments too
        // (`code --wait`)
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(format!("{} \"$@\"", self.command))
            .arg("sh");
        command
    }

    /// The editor's command, to add arguments to.
    #[cfg(not(unix))]
    fn shell(&self) -> Command {
        let mut words = self.command.split_whitespace();
        let mut command = Command::new(words.next().unwrap_or(DEFAULT_EDITOR));
        command.args(words);
        command
    }
}

impl fmt::Display for Editor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.command)
    }
}

/// Write the `.helix/languages.toml` in `dir` that makes `server` the
/// language server of `file`. Returns whether Helix will find it there: not
/// when the directory already has one that says something else.
fn write_helix_config(dir: &Path, file: &Path, server: &LanguageServer) -> anyhow::Result<bool> {
    let config = helix_languages(file, server)?;
    let helix = dir.join(".helix");
    let path = helix.join("languages.toml");
    match std::fs::read_to_string(&path) {
        Ok(existing) => return Ok(existing == config),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    }
    std::fs::create_dir_all(&helix)
        .and_then(|()| std::fs::write(&path, config))
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(true)
}

/// The `languages.toml` that makes `server` the only language server of
/// `file`. Helix merges it over the user's own, by the language's name.
fn helix_languages(file: &Path, server: &LanguageServer) -> anyhow::Result<String> {
    let utf8 = |what: &OsStr| {
        what.to_str()
            .map(str::to_owned)
            .with_context(|| format!("{} is not UTF-8", Path::new(what).display()))
    };
    let name = toml_string(&server.name);
    let command = toml_string(&utf8(server.command.as_os_str())?);
    let args: Vec<String> = server.args.iter().map(|arg| toml_string(arg)).collect();
    // By its name as well, for a document that isn't called `*.ron`
    let glob = toml_string(&glob_escape(&utf8(file.file_name().unwrap_or_default())?));

    Ok(format!(
        "[language-server.{name}]\n\
         command = {command}\n\
         args = [{args}]\n\
         \n\
         [[language]]\n\
         name = \"ron\"\n\
         file-types = [\"ron\", {{ glob = {glob} }}]\n\
         language-servers = [{name}]\n",
        args = args.join(", "),
    ))
}

/// `value` as a TOML basic string, quotes included.
fn toml_string(value: &str) -> String {
    let mut string = String::with_capacity(value.len() + 2);
    string.push('"');
    for c in value.chars() {
        match c {
            '"' => string.push_str("\\\""),
            '\\' => string.push_str("\\\\"),
            c if c.is_control() => string.push_str(&format!("\\u{:04X}", c as u32)),
            c => string.push(c),
        }
    }
    string.push('"');
    string
}

/// The glob that matches `name` and nothing else.
fn glob_escape(name: &str) -> String {
    let mut glob = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '?' | '*' | '[' | ']' | '{' | '}' => glob.extend(['[', c, ']']),
            c => glob.push(c),
        }
    }
    glob
}

/// The Ex command that starts `server` on the buffer Neovim opens, which a
/// `-c` argument runs once the file is loaded.
fn neovim_start(dir: &Path, server: &LanguageServer) -> String {
    let cmd: Vec<String> = std::iter::once(server.command.as_os_str())
        .chain(server.args.iter().map(OsStr::new))
        .map(lua_string)
        .collect();
    format!(
        "lua vim.lsp.start({{name={},cmd={{{}}},root_dir={}}})",
        lua_string(OsStr::new(&server.name)),
        cmd.join(","),
        lua_string(dir.as_os_str()),
    )
}

/// `value` as a Lua string, quotes included. Every byte that could mean
/// something to Lua or to the Ex command line the string is written on is
/// written as its decimal escape.
fn lua_string(value: &OsStr) -> String {
    let mut string = String::from("\"");
    for &byte in value.as_encoded_bytes() {
        match byte {
            b'/' | b'.' | b'_' | b'-' => string.push(byte as char),
            byte if byte.is_ascii_alphanumeric() => string.push(byte as char),
            byte => string.push_str(&format!("\\{byte:03}")),
        }
    }
    string.push('"');
    string
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its own for a test, removed when dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new(test: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("roniker-editor-{}-{test}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn server() -> LanguageServer {
        LanguageServer::new("custom-lsp", "/opt/custom/bin/custom", ["lsp"])
    }

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn test_editor_kind_goes_by_the_program_name() {
        for (command, kind) in [
            ("hx", Kind::Helix),
            ("helix", Kind::Helix),
            ("/usr/bin/hx", Kind::Helix),
            ("  hx --vsplit", Kind::Helix),
            ("hx.exe", Kind::Helix),
            ("nvim", Kind::Neovim),
            ("/opt/nvim/bin/nvim -p", Kind::Neovim),
            ("vi", Kind::Other),
            ("vim", Kind::Other),
            ("code --wait", Kind::Other),
            // The program is `env`, whatever it goes on to run
            ("env TERM=xterm hx", Kind::Other),
            ("nvim-qt", Kind::Other),
        ] {
            assert_eq!(Editor::new(command).kind(), kind, "{command}");
        }
    }

    #[test]
    fn test_blank_editor_is_vi() {
        assert_eq!(Editor::new("").to_string(), "vi");
        assert_eq!(Editor::new("  \t").to_string(), "vi");
        assert_eq!(Editor::new("code --wait").to_string(), "code --wait");
    }

    #[test]
    fn test_helix_languages() {
        assert_eq!(
            helix_languages(Path::new("/tmp/edit/custom.ron"), &server()).unwrap(),
            r#"[language-server."custom-lsp"]
command = "/opt/custom/bin/custom"
args = ["lsp"]

[[language]]
name = "ron"
file-types = ["ron", { glob = "custom.ron" }]
language-servers = ["custom-lsp"]
"#
        );
    }

    #[test]
    fn test_helix_languages_escapes() {
        let server = LanguageServer::new(
            "a\"b",
            "C:\\Program Files\\custom.exe",
            ["--registry", "http://h\n", "lsp"],
        );
        let config = helix_languages(Path::new("/tmp/edit/app[1]*.conf"), &server).unwrap();
        assert!(config.contains(r#"[language-server."a\"b"]"#), "{config}");
        assert!(
            config.contains(r#"command = "C:\\Program Files\\custom.exe""#),
            "{config}"
        );
        assert!(
            config.contains(r#"args = ["--registry", "http://h\u000A", "lsp"]"#),
            "{config}"
        );
        assert!(
            config.contains(r#"{ glob = "app[[]1[]][*].conf" }"#),
            "{config}"
        );
        assert!(
            config.contains(r#"language-servers = ["a\"b"]"#),
            "{config}"
        );
    }

    #[test]
    fn test_lua_string() {
        assert_eq!(
            lua_string(OsStr::new("/opt/a-b_c.d/x1")),
            r#""/opt/a-b_c.d/x1""#
        );
        assert_eq!(
            lua_string(OsStr::new("a b\"c\\d|e\n")),
            r#""a\032b\034c\092d\124e\010""#
        );
        // Lua strings hold bytes: each byte of a character is escaped
        assert_eq!(lua_string(OsStr::new("é")), r#""\195\169""#);
    }

    #[test]
    fn test_neovim_start() {
        assert_eq!(
            neovim_start(Path::new("/tmp/edit"), &server()),
            r#"lua vim.lsp.start({name="custom-lsp",cmd={"/opt/custom/bin/custom","lsp"},root_dir="/tmp/edit"})"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_helix_command_writes_its_config_next_to_the_file() {
        let dir = Dir::new("helix");
        let file = dir.0.join("custom.ron");
        let config = dir.0.join(".helix/languages.toml");

        // Twice, as an application that runs the editor again does
        for _ in 0..2 {
            let command = Editor::new("hx -w .").command(&file, &server()).unwrap();
            assert_eq!(command.get_program(), "sh");
            assert_eq!(
                args(&command),
                ["-c", "hx -w . \"$@\"", "sh", file.to_str().unwrap()]
            );
            assert_eq!(command.get_current_dir(), Some(dir.0.as_path()));
            assert_eq!(
                std::fs::read_to_string(&config).unwrap(),
                helix_languages(&file, &server()).unwrap()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_helix_command_leaves_another_config_alone() {
        let dir = Dir::new("helix-taken");
        let file = dir.0.join("custom.ron");
        let config = dir.0.join(".helix/languages.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "# mine\n").unwrap();

        let command = Editor::new("hx").command(&file, &server()).unwrap();
        assert_eq!(
            args(&command),
            ["-c", "hx \"$@\"", "sh", file.to_str().unwrap()]
        );
        assert_eq!(command.get_current_dir(), None);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "# mine\n");
    }

    #[cfg(unix)]
    #[test]
    fn test_neovim_command_starts_the_server() {
        let dir = Dir::new("neovim");
        let file = dir.0.join("custom.ron");

        let command = Editor::new("nvim").command(&file, &server()).unwrap();
        assert_eq!(
            args(&command),
            [
                "-c",
                "nvim \"$@\"",
                "sh",
                "-c",
                &neovim_start(&dir.0, &server()),
                file.to_str().unwrap()
            ]
        );
        assert_eq!(command.get_current_dir(), None);
        assert!(!dir.0.join(".helix").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_other_editor_command_is_the_editor_on_the_file() {
        let dir = Dir::new("other");
        let file = dir.0.join("custom.ron");

        let command = Editor::new("code --wait")
            .command(&file, &server())
            .unwrap();
        assert_eq!(
            args(&command),
            ["-c", "code --wait \"$@\"", "sh", file.to_str().unwrap()]
        );
        assert_eq!(command.get_current_dir(), None);
        assert!(!dir.0.join(".helix").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_command_resolves_a_relative_file() {
        let command = Editor::new("vi")
            .command(Path::new("custom.ron"), &server())
            .unwrap();
        let file = std::env::current_dir().unwrap().join("custom.ron");
        assert_eq!(args(&command).last().unwrap(), file.to_str().unwrap());
    }
}
