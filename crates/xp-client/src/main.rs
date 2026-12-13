use clap::{Parser, ValueEnum};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Role {
    Core,
    Daemon,
}

#[derive(Debug, Parser)]
#[command(name = "xp-client")]
struct Args {
    #[arg(long, value_enum)]
    role: Role,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    match args.role {
        Role::Core => println!("core role: not implemented yet"),
        Role::Daemon => println!("daemon role: not implemented yet"),
    }
    Ok(())
}
