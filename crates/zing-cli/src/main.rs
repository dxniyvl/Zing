#[tokio::main]
async fn main() -> anyhow::Result<()> {
    zing_cli::run_from_env().await
}
