pub mod cmd_issue;
pub mod cmd_pr;
pub mod cmd_promote;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "agh",
    version,
    about = "AgentGithub: Local-first Git-native forge for AI coding agents"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Print workspace health and version information.
    Status,
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Status => {
            println!(
                "AgentGithub v{} (foundation ready)",
                env!("CARGO_PKG_VERSION")
            );
        }
    }
}
