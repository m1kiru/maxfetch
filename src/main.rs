use clap::Parser;

use maxfetch::cli::{Cli, run};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(maxfetch::tui::OWNER_ARG.as_ref()) {
        return maxfetch::tui::run_owner().await;
    }
    let cli = Cli::parse();
    run(cli).await
}
