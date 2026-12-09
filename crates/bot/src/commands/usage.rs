use std::{collections::BTreeMap, fmt};

use super::{CachedGuildConfig, behaviors, mod_reason_dm};
use crate::types::{Behavior, CommandDef};

const REPLY_TEMPLATE: &str =
    "{flavor} {problem}\nUsage: {usage}\nExample: {example}\nSee {help} for details.";
const HELP_DETAIL_TEMPLATE: &str = "**{command}** {description} `{category}`\nAliases: {aliases}\nUsage: {usage}\nRequires: {permission}";

pub(super) const BAN_MINUTES_FLAG: &str = "--minutes";
pub(super) const LIST: &str = "list";
pub(super) const GET: &str = "get";
pub(super) const SET: &str = "set";
pub(super) const RESET: &str = "reset";
pub(super) const TOGGLE: &str = "toggle";
pub(super) const DRYRUN: &str = "dryrun";
pub(super) const UNSET: &str = "unset";

#[derive(Debug)]
pub(super) struct ArgumentError {
    name: &'static str,
    problem: ArgumentProblem,
    action: Option<&'static str>,
}

#[derive(Debug)]
enum ArgumentProblem {
    Missing,
    Invalid(String),
}

impl ArgumentError {
    pub(super) fn missing(name: &'static str) -> Self {
        Self {
            name,
            problem: ArgumentProblem::Missing,
            action: None,
        }
    }

    pub(super) fn invalid(name: &'static str, expected: impl Into<String>) -> Self {
        Self {
            name,
            problem: ArgumentProblem::Invalid(expected.into()),
            action: None,
        }
    }

    pub(super) fn unresolved_user() -> Self {
        Self::invalid(
            "user",
            "I couldn't find that user. Try a mention or numeric user ID.",
        )
    }

    pub(super) fn for_action(mut self, action: &'static str) -> Self {
        self.action = Some(action);
        self
    }
}

impl fmt::Display for ArgumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.problem {
            ArgumentProblem::Missing => write!(f, "Missing argument `{}`.", self.name),
            ArgumentProblem::Invalid(expected) => {
                write!(f, "Invalid argument `{}`. {expected}", self.name)
            }
        }
    }
}

impl std::error::Error for ArgumentError {}

pub(super) enum Invocation<'a> {
    Prefix(&'a str),
    Slash(&'a str),
}

pub(super) fn reply(
    error: &ArgumentError,
    cfg: &CachedGuildConfig,
    command: &CommandDef,
    invocation: Invocation<'_>,
) -> String {
    let flavor = match (&command.behavior, &error.problem, error.name) {
        (Behavior::Ban { .. }, ArgumentProblem::Missing, "user") => {
            "Who's getting the hammer? I need a user."
        }
        (Behavior::Ban { .. }, _, _) => "Hold the ban hammer.",
        _ => "Let's give that another try.",
    };
    let help = cfg
        .find_command("help")
        .filter(|cmd| cmd.enabled && matches!(cmd.behavior, Behavior::Help))
        .or_else(|| {
            cfg.commands
                .values()
                .filter(|cmd| cmd.enabled && matches!(cmd.behavior, Behavior::Help))
                .min_by_key(|cmd| &cmd.name)
        })
        .map_or("help", |cmd| cmd.name.as_str());
    let (name, (usage, example), help) = match invocation {
        Invocation::Prefix(name) => {
            let prefix = &cfg.settings.prefix;
            (
                format!("{prefix}{name}"),
                prefix_syntax(command, error.action),
                format!("{prefix}{help} {}", command.name),
            )
        }
        Invocation::Slash(name) => (
            format!("/{name}"),
            slash_syntax(command, error.action),
            format!(
                "/{} command:{}",
                super::sanitize_slash_name(help),
                command.name
            ),
        ),
    };
    crate::templates::render(
        REPLY_TEMPLATE,
        &BTreeMap::from([
            ("flavor".into(), flavor.into()),
            ("problem".into(), error.to_string()),
            ("usage".into(), code_span(&command_line(&name, &usage))),
            ("example".into(), code_span(&command_line(&name, &example))),
            ("help".into(), code_span(&help)),
        ]),
    )
}

pub(super) fn help_detail(command: &CommandDef, prefix: &str, is_prefix: bool) -> String {
    let name = if is_prefix {
        format!("{prefix}{}", command.name)
    } else {
        format!("/{}", super::sanitize_slash_name(&command.name))
    };
    // Saved usage is prefix text. Effective built-ins retain their shipped name
    // and only use saved text when an operator has customized it.
    let generated_prefix = is_prefix
        && jmodguard::defaults::default_commands()
            .into_iter()
            .any(|shipped| {
                shipped.name == command.name
                    && (command.usage.is_empty() || command.usage == shipped.usage)
            });
    let usage = if !is_prefix {
        let (usage, _) = slash_syntax(command, None);
        command_line(&name, &usage)
    } else if generated_prefix {
        let (usage, _) = prefix_syntax(command, None);
        command_line(&name, &usage)
    } else {
        command.usage.clone()
    };
    let aliases = if command.aliases.is_empty() {
        "-".to_string()
    } else {
        command.aliases.join(", ")
    };
    crate::templates::render(
        HELP_DETAIL_TEMPLATE,
        &BTreeMap::from([
            ("command".into(), name),
            ("description".into(), command.description.clone()),
            ("category".into(), command.category.clone()),
            ("aliases".into(), aliases),
            ("usage".into(), code_span(&usage)),
            (
                "permission".into(),
                if command.behavior.is_system_admin_only() {
                    "system admin only".into()
                } else {
                    command.permission.clone()
                },
            ),
        ]),
    )
}

fn command_line(name: &str, args: &str) -> String {
    if args.is_empty() {
        name.to_owned()
    } else {
        format!("{name} {args}")
    }
}

fn code_span(command: &str) -> String {
    if !command.contains('`') {
        return format!("`{command}`");
    }
    // A guild prefix can contain backticks. Keep the actual invocable text
    // inside a delimiter longer than any run of backticks in that text.
    let longest = command.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    format!("{fence} {command} {fence}")
}

struct PrefixArg {
    syntax: String,
    required: bool,
    example: &'static str,
}

impl PrefixArg {
    fn new(syntax: impl Into<String>, required: bool, example: &'static str) -> Self {
        Self {
            syntax: syntax.into(),
            required,
            example,
        }
    }
}

fn usage_options(command: &CommandDef) -> Vec<behaviors::OptionSpec> {
    let mut specs = behaviors::slash_spec(&command.behavior);
    if let Behavior::Plan { steps } = &command.behavior
        && !super::plans::plan_requires_target(steps)
        && !super::plans::plan_permission_allows_target(&command.permission)
    {
        // The registered option describes what the steps can do. A
        // self-service plan's permission limits those steps to the caller.
        specs.retain(|spec| spec.name != "user");
    }
    specs
}

// Start with the shared option definitions and account for prefix-only
// positions, flags and defaults.
fn prefix_syntax(command: &CommandDef, action: Option<&str>) -> (String, String) {
    let behavior = &command.behavior;
    let mut args: Vec<_> = usage_options(command)
        .into_iter()
        .map(|spec| PrefixArg::new(spec.name, spec.required, argument_example(spec.name)))
        .collect();
    match behavior {
        Behavior::Ban { .. } | Behavior::Kick { .. } => {
            // Prefix parsing strips --dm immediately after the target.
            args.pop();
            args.insert(1, PrefixArg::new(mod_reason_dm::PREFIX_DM_FLAG, false, ""));
            if matches!(behavior, Behavior::Ban { .. }) {
                args[2] = PrefixArg::new(format!("{BAN_MINUTES_FLAG} N"), false, "--minutes 60");
            }
        }
        Behavior::Banlist => args.push(PrefixArg::new("limit", false, "10")),
        Behavior::Timeout { .. } => {
            // The prefix parser reaches the reason only after consuming minutes.
            let reason = args.pop().expect("timeout has a reason option");
            let minutes = &mut args[1];
            minutes.syntax = format!("{} [{}]", minutes.syntax, reason.syntax);
            let (usage, example) = render(&args);
            return (usage, format!("{example} {}", reason.example));
        }
        Behavior::Warn { .. } | Behavior::Slowmode { .. } | Behavior::Testregex => {
            // The prefix forms have defaults, even though slash requires these options.
            if let Some(last) = args.last_mut() {
                last.required = false;
            }
        }
        Behavior::Say => args.insert(0, PrefixArg::new("#channel", false, "")),
        Behavior::Plan { steps } if super::plans::plan_requires_target(steps) => {
            args[0].required = true;
        }
        Behavior::Template { .. } | Behavior::Rule { .. } | Behavior::Logchannel { .. } => {
            let (choices, example_action) = match behavior {
                Behavior::Template { .. } => ([LIST, GET, SET, RESET].join("|"), GET),
                Behavior::Rule { .. } => ([LIST, TOGGLE, DRYRUN].join("|"), DRYRUN),
                _ => ([LIST, SET, UNSET].join("|"), SET),
            };
            if matches!(behavior, Behavior::Rule { .. }) {
                args.swap(0, 1);
                args[1] = PrefixArg::new("rule", false, "mention_spam");
                args[2].syntax = "on|off".into();
            }
            if matches!(behavior, Behavior::Logchannel { .. }) {
                args[2].syntax = "#channel".into();
            }
            match action {
                Some(action) => {
                    let (required, optional) = action_arguments(behavior, action);
                    args.truncate(1 + required.len() + optional.len());
                    for arg in args.iter_mut().skip(1).take(required.len()) {
                        arg.required = true;
                    }
                    let (tail, example) = render(&args[1..]);
                    return (format!("{action} {tail}"), format!("{action} {example}"));
                }
                None => {
                    args[0] = PrefixArg::new(choices, false, example_action);
                    if matches!(behavior, Behavior::Template { .. }) {
                        args[2].example = "";
                    }
                }
            }
        }
        _ => {}
    }
    render(&args)
}

// The registration covers the whole command. After an action has been
// selected, both kinds of usage can show its actual execution requirements.
fn action_arguments(
    behavior: &Behavior,
    action: &str,
) -> (&'static [&'static str], &'static [&'static str]) {
    match (behavior, action) {
        (Behavior::Template { .. }, SET) => (&["event", "text"], &[]),
        (Behavior::Template { .. }, GET | RESET) | (Behavior::Logchannel { .. }, UNSET) => {
            (&["event"], &[])
        }
        (Behavior::Logchannel { .. }, SET) => (&["event", "channel"], &[]),
        (Behavior::Rule { .. }, TOGGLE) => (&["name"], &[]),
        (Behavior::Rule { .. }, DRYRUN) => (&["name"], &["value"]),
        _ => (&[], &[]),
    }
}

fn slash_syntax(command: &CommandDef, action: Option<&str>) -> (String, String) {
    let behavior = &command.behavior;
    let mut usage = Vec::new();
    let mut examples = Vec::new();
    let (required, optional) = action.map_or((&[][..], &[][..]), |action| {
        action_arguments(behavior, action)
    });
    let plan_requires_user = matches!(
        behavior,
        Behavior::Plan { steps } if super::plans::plan_requires_target(steps)
    );
    for spec in usage_options(command) {
        if let Some(action) = action {
            if spec.name == "action" {
                let option = format!("action:{action}");
                usage.push(option.clone());
                examples.push(option);
                continue;
            }
            if !required.contains(&spec.name) && !optional.contains(&spec.name) {
                continue;
            }
        }
        let option = format!("{}:<{}>", spec.name, spec.name);
        usage.push(
            if spec.required
                || required.contains(&spec.name)
                || (plan_requires_user && spec.name == "user")
            {
                option
            } else {
                format!("[{option}]")
            },
        );
        let example = match (behavior, spec.name) {
            (Behavior::Rule { .. }, "action") => DRYRUN,
            (Behavior::Rule { .. }, "name") => "mention_spam",
            (Behavior::Template { .. }, "action") => GET,
            (Behavior::Template { .. }, "text") if action.is_none() => "",
            (Behavior::Logchannel { .. }, "action") => SET,
            (_, name) => argument_example(name),
        };
        if !example.is_empty() {
            examples.push(format!("{}:{example}", spec.name));
        }
    }
    (usage.join(" "), examples.join(" "))
}

fn argument_example(name: &str) -> &'static str {
    match name {
        "user" => "42",
        "reason" => "repeated spam",
        "minutes" => "60",
        "count" => "10",
        "seconds" => "15",
        "prefix" => "?",
        "pattern" => "spam",
        "sample" => "example spam",
        "text" => "Please read the rules",
        "event" => "mod_action",
        "channel" => "<#42>",
        "command" => "ban",
        "name" => "ModGuard",
        "value" => "on",
        _ => "",
    }
}

fn render(args: &[PrefixArg]) -> (String, String) {
    let usage = args
        .iter()
        .map(|arg| {
            if arg.required {
                format!("<{}>", arg.syntax)
            } else {
                format!("[{}]", arg.syntax)
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let example = args
        .iter()
        .map(|arg| arg.example)
        .filter(|example| !example.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (usage, example)
}
