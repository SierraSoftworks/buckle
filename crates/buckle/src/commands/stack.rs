//! `buckle stack`: work on a Terraform stack from a host its runner selects,
//! through the agent there.

use super::via_agent::{self, AgentArgs};
use clap::{Args, Subcommand};
use std::io::{Read, Write};
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct StackArgs {
    #[command(subcommand)]
    pub what: StackCommand,
}

#[derive(Subcommand, Debug)]
pub enum StackCommand {
    /// Move a stack's state in or out of Buckle.
    #[command(subcommand)]
    State(StateCommand),
}

#[derive(Subcommand, Debug)]
pub enum StateCommand {
    /// Print the stack's state, decrypted. It may hold secrets.
    Pull(PullArgs),
    /// Give the stack a state that was kept elsewhere until now (Terraform
    /// Cloud, a local file). Buckle encrypts it.
    Push(PushArgs),
}

#[derive(Args, Debug)]
pub struct PullArgs {
    /// The stack.
    #[arg(value_name = "NAME")]
    pub stack: String,

    #[command(flatten)]
    pub agent: AgentArgs,
}

#[derive(Args, Debug)]
pub struct PushArgs {
    /// The stack.
    #[arg(value_name = "NAME")]
    pub stack: String,

    /// The state file, as `terraform state pull` prints it; `-` for stdin.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,

    /// Take the place of a state the stack already has.
    #[arg(long)]
    pub replace: bool,

    #[command(flatten)]
    pub agent: AgentArgs,
}

pub async fn run(args: StackArgs) -> buckle_core::Result<i32> {
    let notes = &mut std::io::stderr();
    let StackCommand::State(command) = args.what;
    match command {
        StateCommand::Pull(args) => {
            let state = via_agent::stack_state(&args.agent, args.stack, None, false, notes).await?;
            let mut out = std::io::stdout();
            out.write_all(&state.unwrap_or_default())
                .and_then(|()| out.flush())
                .map_err(|e| {
                    buckle_core::error::wrap_user(
                        e,
                        "The state could not be written to standard output.",
                        &["Send it to a file only you may read, on a disk with room."],
                    )
                })?;
        }
        StateCommand::Push(args) => {
            let state = read(&args.file)?;
            let stack = args.stack.clone();
            via_agent::stack_state(&args.agent, args.stack, Some(state), args.replace, notes)
                .await?;
            println!("{stack} has the state now");
        }
    }
    Ok(0)
}

fn read(file: &std::path::Path) -> buckle_core::Result<Vec<u8>> {
    let state = if file.as_os_str() == "-" {
        let mut state = Vec::new();
        std::io::stdin().read_to_end(&mut state).map(|_| state)
    } else {
        std::fs::read(file)
    };
    state.map_err(|e| {
        buckle_core::error::wrap_user(
            e,
            format!("Could not read the state from {}.", file.display()),
            &["Give the file `terraform state pull` wrote, or - to read it from standard input."],
        )
    })
}
