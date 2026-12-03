use std::fmt::Write as _;

use clap::Command;

use crate::test_support::assert_committed;

pub(crate) fn assert_help(file: &str, command: Command) {
    let mut command = command.term_width(100);
    command.build();
    let mut text = String::new();
    pages(&mut command, &mut Vec::new(), &mut text);
    assert_committed(&format!("help/{file}"), &text);
}

fn pages(command: &mut Command, path: &mut Vec<String>, text: &mut String) {
    path.push(command.get_name().to_owned());
    let mut page = command
        .clone()
        .mut_args(|arg| arg.hide_env_values(true))
        .render_long_help()
        .to_string();
    page.truncate(page.trim_end().len());
    let _ = write!(text, "$ {} --help\n{page}\n\n", path.join(" "));
    for sub in command
        .get_subcommands_mut()
        .filter(|sub| !sub.is_hide_set())
    {
        if sub.get_name() != "help" {
            pages(sub, path, text);
        }
    }
    path.pop();
}
