mod config;
mod inner;

use std::rc::Rc;

pub use ego_tree;
use ego_tree::Tree;
use std::path::PathBuf;

pub use config::{Config, ConfigValues};
pub use inner::{get_tabs, TabList};

#[derive(Clone, Hash, Eq, PartialEq)]
pub enum Command {
    Raw(String),
    LocalFile {
        executable: String,
        args: Vec<String>,
        // The file path is included within the arguments; don't pass this in addition
        file: PathBuf,
    },
    None, // Directory
}

/// Quote a value for POSIX `sh` so it is passed as one literal word.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Build one `sh` script that runs every command in order.
///
/// Each command runs in its own process, so an `exit` in one does not end the batch and
/// `set -e` inside it still works. A failure does not stop later commands, but the batch
/// exits with the last failing status, so an early failure is never reported as success.
/// Paths and arguments are quoted, so spaces or shell characters in them are taken literally.
pub fn batch_script(commands: &[&Command]) -> String {
    let mut script = String::new();
    for command in commands {
        match command {
            Command::Raw(prompt) => {
                script.push_str(&format!(
                    "sh -c {} || linutil_failed=$?\n",
                    shell_quote(prompt)
                ));
            }
            Command::LocalFile {
                executable,
                args,
                file,
            } => {
                let mut line = String::from("(");
                if let Some(parent) = file.parent() {
                    line.push_str(&format!(
                        "cd {} && ",
                        shell_quote(&parent.to_string_lossy())
                    ));
                }
                line.push_str("exec ");
                line.push_str(&shell_quote(executable));
                for arg in args {
                    line.push(' ');
                    line.push_str(&shell_quote(arg));
                }
                line.push_str(") || linutil_failed=$?\n");
                script.push_str(&line);
            }
            Command::None => {}
        }
    }
    script.push_str("exit ${linutil_failed:-0}\n");
    script
}

#[derive(Clone, Hash, Eq, PartialEq)]
pub struct Tab {
    pub name: String,
    pub tree: Tree<Rc<ListNode>>,
}

#[derive(Clone, Hash, Eq, PartialEq)]
pub struct ListNode {
    pub name: String,
    pub description: String,
    pub command: Command,
    pub task_list: String,
    pub multi_select: bool,
}

impl Tab {
    fn find_command_by_name(&self, name: &str) -> Option<Rc<ListNode>> {
        self.tree.root().descendants().find_map(|node| {
            let node_value = node.value();
            (node_value.name == name && !node.has_children()).then_some(node_value.clone())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temp_dir::TempDir;

    pub(crate) fn create_temp_dir() -> TempDir {
        TempDir::with_prefix("linutil_test").unwrap()
    }

    pub(crate) fn create_tab() -> Tab {
        let command = Rc::new(ListNode {
            name: "command1".to_string(),
            description: "herro word :3".to_string(),
            command: Command::Raw("echo 'cat memes 🙀'".to_string()),
            task_list: "".to_string(),
            multi_select: false,
        });

        Tab {
            name: "TestTab".to_string(),
            tree: Tree::new(command),
        }
    }

    pub(crate) fn create_tab_list() -> TabList {
        TabList(vec![create_tab()], create_temp_dir())
    }

    #[test]
    fn test_find_command_by_name() {
        let tab = create_tab();
        let found_command = tab.find_command_by_name("command1");

        assert!(found_command.is_some());
        assert_eq!(found_command.unwrap().name, "command1");
        assert!(tab.find_command_by_name("nonexistent").is_none());
    }

    fn run_batch(commands: &[Command]) -> std::process::Output {
        let refs: Vec<&Command> = commands.iter().collect();
        std::process::Command::new("sh")
            .args(["-c", &batch_script(&refs)])
            .output()
            .unwrap()
    }

    #[test]
    fn test_batch_reports_early_failure() {
        let output = run_batch(&[
            Command::Raw("exit 3".to_string()),
            Command::Raw("printf 'next\\n'".to_string()),
        ]);
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"next\n");
    }

    #[test]
    fn test_batch_preserves_inline_errexit() {
        let output = run_batch(&[
            Command::Raw("set -e; false; printf 'continued\\n'".to_string()),
            Command::Raw("printf 'next\\n'".to_string()),
        ]);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(output.stdout, b"next\n");
    }

    #[test]
    fn test_batch_preserves_inline_shell_quoting() {
        let output = run_batch(&[Command::Raw(
            "value='quoted'; printf \"%s\\n\" \"it's $value\" \"$(printf substitution)\"\ncat <<'EOF'\n$literal `literal`\nEOF".to_string(),
        )]);
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            b"it's quoted\nsubstitution\n$literal `literal`\n"
        );
    }

    #[test]
    fn test_batch_quotes_script_paths() {
        let temp_dir = create_temp_dir();
        // A directory name with a space and shell syntax that must not run.
        let dir = temp_dir.path().join("my dir $(touch pwned)");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("it's.sh");
        std::fs::write(&file, "printf '%s\\n' \"$(basename \"$PWD\")\"\n").unwrap();

        let output = run_batch(&[
            Command::LocalFile {
                executable: "/bin/sh".to_string(),
                args: vec!["-e".to_string(), file.to_string_lossy().to_string()],
                file: file.clone(),
            },
            Command::Raw("pwd".to_string()),
        ]);
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut lines = stdout.lines();
        assert_eq!(lines.next(), Some("my dir $(touch pwned)"));
        // The script's `cd` must not leak into the next command.
        assert_ne!(lines.next(), Some(dir.to_str().unwrap()));
        assert!(!temp_dir.path().join("pwned").exists());
        assert!(!std::path::Path::new("pwned").exists());
    }
}
