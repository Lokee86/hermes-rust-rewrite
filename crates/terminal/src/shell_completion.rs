//! Generate shell completions from the CLI parser, without a running gateway.
use clap::Command;

fn names(cmd: &Command) -> Vec<String> {
    let mut names: Vec<_> = cmd
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set())
        .map(|sub| sub.get_name().to_string())
        .collect();
    for option in cmd.get_arguments().filter(|arg| !arg.is_hide_set()) {
        if let Some(long) = option.get_long() {
            names.push(format!("--{long}"))
        }
        if let Some(short) = option.get_short() {
            names.push(format!("-{short}"))
        }
    }
    names.sort();
    names.dedup();
    names
}

pub fn render(cmd: &Command, shell: &str) -> String {
    let words = names(cmd).join(" ");
    match shell {
        "fish" => ["mercury", "mercury-cli"]
            .iter()
            .flat_map(|bin| {
                names(cmd).into_iter().map(move |name| {
                    let spec = if let Some(long) = name.strip_prefix("--") {
                        format!("-l {long}")
                    } else if let Some(short) = name.strip_prefix('-') {
                        format!("-s {short}")
                    } else {
                        format!("-n __fish_use_subcommand -a {name}")
                    };
                    format!("complete -c {bin} {spec}")
                })
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "zsh" => format!(
            "#compdef mercury mercury-cli\n_mercury() {{ local -a opts; opts=({words}); _describe 'mercury' opts }}\ncompdef _mercury mercury mercury-cli"
        ),
        _ => {
            let branches = cmd
                .get_subcommands()
                .map(|sub| format!("    {}) opts='{}' ;;", sub.get_name(), names(sub).join(" ")))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "_mercury() {{\n  local opts='{words}'\n  case \"\u{24}{{COMP_WORDS[1]}}\" in\n{branches}\n  esac\n  COMPREPLY=( $(compgen -W \"$opts\" -- \"\u{24}{{COMP_WORDS[COMP_CWORD]}}\") )\n}}\ncomplete -F _mercury mercury mercury-cli"
            )
        }
    }
}

#[test]
fn completions_omit_hidden_commands_and_arguments_for_both_names() {
    let cmd = Command::new("mercury-cli")
        .subcommand(Command::new("chat"))
        .subcommand(Command::new("internal").hide(true))
        .arg(clap::Arg::new("profile").short('p').long("profile"))
        .arg(clap::Arg::new("hidden").long("private").hide(true));
    assert_eq!(names(&cmd), ["--profile", "-p", "chat"]);
    let fish = render(&cmd, "fish");
    assert!(fish.contains("complete -c mercury-cli -l profile"));
    assert!(fish.contains("complete -c mercury -s p"));
    assert!(!fish.contains("internal") && !fish.contains("private"));
    assert!(render(&cmd, "zsh").starts_with("#compdef mercury mercury-cli"));
    assert!(render(&cmd, "bash").contains("complete -F _mercury mercury mercury-cli"));
}
