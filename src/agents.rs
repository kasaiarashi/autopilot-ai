//! Agent adapters. Each agent CLI is described by data (`agents/*.toml`), so a new CLI needs no code.

use crate::store::{CLAUDE, CLAUDE_API, Config};
use crate::worker::transcript::Format;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const BUILTINS: [&str; 5] = [
    include_str!("../agents/claude.toml"),
    include_str!("../agents/agy.toml"),
    include_str!("../agents/codex.toml"),
    include_str!("../agents/copilot.toml"),
    include_str!("../agents/cursor.toml"),
];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub name: String,
    pub display: String,
    /// Program names to look for on PATH, in order. A full path also works.
    pub commands: Vec<String>,
    /// Arguments of a headless session. `{prompt}`, `{job_dir}`, `{temp_dir}` and `{workdir}` are replaced.
    pub args: Vec<String>,
    /// Added when the job names a model. `{model}` is replaced.
    #[serde(default)]
    pub model_args: Vec<String>,
    /// The folder that holds the user's skills, relative to the user's home folder.
    #[serde(default)]
    pub skill_dir: Option<String>,
    /// Added in a Perforce job, for an agent that can run hooks. `{settings}` is replaced with a
    /// settings file in the form of Claude Code, whose hooks open files before the agent writes them.
    #[serde(default)]
    pub hook_args: Vec<String>,
    /// The format of the output, for the live transcript.
    #[serde(default)]
    pub stream: Format,
    /// More regular expressions that mark a usage limit in this agent's error output.
    #[serde(default)]
    pub limit_patterns: Vec<String>,
    /// How the user runs an installed skill.
    #[serde(default = "default_invoke")]
    pub invoke: String,
    /// False for adapters that were written from documentation and never run for real.
    #[serde(default)]
    pub tested: bool,
}

fn default_invoke() -> String {
    "/autopilot".to_string()
}

/// A change to a built-in agent in `config.toml`, or a new agent (which needs `commands` and `args`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_dir: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub limit_patterns: Vec<String>,
}

pub fn builtins() -> Vec<Agent> {
    BUILTINS
        .iter()
        .map(|text| toml::from_str(text).expect("a built-in agent file is valid"))
        .collect()
}

/// The built-in agents with the user's changes, plus the user's own agents.
pub fn all(config: &Config) -> Result<BTreeMap<String, Agent>> {
    let mut agents: BTreeMap<String, Agent> = builtins()
        .into_iter()
        .map(|agent| (agent.name.clone(), agent))
        .collect();
    for (name, change) in &config.agents {
        if !agents.contains_key(name) {
            let (Some(commands), Some(args)) = (&change.commands, &change.args) else {
                bail!("the agent '{name}' in config.toml needs both `commands` and `args`");
            };
            agents.insert(
                name.clone(),
                Agent {
                    name: name.clone(),
                    display: name.clone(),
                    commands: commands.clone(),
                    args: args.clone(),
                    model_args: Vec::new(),
                    hook_args: Vec::new(),
                    skill_dir: None,
                    stream: Format::Text,
                    limit_patterns: Vec::new(),
                    invoke: default_invoke(),
                    tested: false,
                },
            );
        }
        let agent = agents.get_mut(name).expect("inserted above");
        if let Some(commands) = &change.commands {
            agent.commands = commands.clone();
        }
        if let Some(args) = &change.args {
            agent.args = args.clone();
        }
        if let Some(model_args) = &change.model_args {
            agent.model_args = model_args.clone();
        }
        if let Some(hook_args) = &change.hook_args {
            agent.hook_args = hook_args.clone();
        }
        if let Some(skill_dir) = &change.skill_dir {
            agent.skill_dir = Some(skill_dir.clone());
        }
        agent.args.extend(change.extra_args.iter().cloned());
        agent
            .limit_patterns
            .extend(change.limit_patterns.iter().cloned());
    }
    // Claude Code once more, paid by the API key. It follows the user's changes to `claude`.
    if config.claude_api.is_set() && !agents.contains_key(CLAUDE_API) {
        let mut api = agents[CLAUDE].clone();
        api.name = CLAUDE_API.into();
        api.display = "Claude Code with an API key".into();
        api.skill_dir = None;
        agents.insert(api.name.clone(), api);
    }
    Ok(agents)
}

pub fn find(config: &Config, name: &str) -> Result<Agent> {
    let mut agents = all(config)?;
    agents.remove(name).with_context(|| {
        let known: Vec<String> = all(config)
            .map(|a| a.into_keys().collect())
            .unwrap_or_default();
        format!("unknown agent '{name}' (known: {})", known.join(", "))
    })
}

pub struct Placeholders<'a> {
    pub prompt: &'a str,
    pub job_dir: &'a Path,
    pub temp_dir: &'a Path,
    pub workdir: &'a Path,
}

impl Agent {
    /// The full path of the agent's program, when it is installed.
    pub fn program(&self) -> Option<PathBuf> {
        self.commands.iter().find_map(|command| which(command))
    }

    /// The arguments that give the agent the hooks of this settings file. Empty when it has none.
    pub fn hook_arguments(&self, settings: &Path) -> Vec<OsString> {
        let settings = settings.to_string_lossy();
        self.hook_args
            .iter()
            .map(|argument| OsString::from(argument.replace("{settings}", &settings)))
            .collect()
    }

    pub fn arguments(&self, values: &Placeholders, model: Option<&str>) -> Vec<OsString> {
        let job_dir = values.job_dir.to_string_lossy();
        let workdir = values.workdir.to_string_lossy();
        let temp_dir = values.temp_dir.to_string_lossy();
        let fill = |argument: &String| {
            // The prompt goes in last, so that text inside it is never replaced.
            OsString::from(
                argument
                    .replace("{job_dir}", &job_dir)
                    .replace("{workdir}", &workdir)
                    .replace("{temp_dir}", &temp_dir)
                    .replace("{prompt}", values.prompt),
            )
        };
        let mut arguments: Vec<OsString> = self.args.iter().map(fill).collect();
        if let Some(model) = model {
            arguments.extend(
                self.model_args
                    .iter()
                    .map(|argument| OsString::from(argument.replace("{model}", model))),
            );
        }
        arguments
    }
}

/// Finds a program like a shell does. On Windows the PATHEXT extensions are tried, so `.cmd` shims are found.
pub fn which(command: &str) -> Option<PathBuf> {
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_lowercase)
            .collect()
    } else {
        Vec::new()
    };
    let candidates = |base: PathBuf| -> Option<PathBuf> {
        if cfg!(windows) {
            if base.extension().is_some() && base.is_file() {
                return Some(base);
            }
            // A file without an extension is not runnable on Windows (npm puts a shell script there).
            extensions.iter().find_map(|extension| {
                let mut name = base.clone().into_os_string();
                name.push(extension);
                Some(PathBuf::from(name)).filter(|p| p.is_file())
            })
        } else {
            Some(base).filter(|p| is_executable(p))
        }
    };
    let direct = Path::new(command);
    if direct.components().count() > 1 {
        return candidates(direct.to_path_buf());
    }
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| candidates(dir.join(command)))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_load_and_take_a_prompt() {
        for agent in builtins() {
            let values = Placeholders {
                prompt: "do {job_dir}",
                job_dir: Path::new("J"),
                temp_dir: Path::new("T"),
                workdir: Path::new("W"),
            };
            let arguments = agent.arguments(&values, Some("m1"));
            assert!(
                arguments.iter().any(|a| a == "do {job_dir}"),
                "{} drops the prompt",
                agent.name
            );
            assert!(arguments.iter().any(|a| a == "m1"), "{}", agent.name);
        }
    }

    #[test]
    fn config_can_extend_and_add_agents() {
        let config: Config = toml::from_str(
            "[agents.claude]\nextra_args = [\"--effort\", \"high\"]\n[agents.mine]\ncommands = [\"mine\"]\nargs = [\"{prompt}\"]\n",
        )
        .unwrap();
        let agents = all(&config).unwrap();
        assert_eq!(agents["claude"].args.last().unwrap(), "high");
        assert_eq!(agents["mine"].commands, ["mine"]);
        let broken: Config = toml::from_str("[agents.bad]\ncommands = [\"x\"]\n").unwrap();
        assert!(all(&broken).is_err());
    }
}
