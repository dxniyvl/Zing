#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> anyhow::Result<()> {
    let worker_threads = 4.min(
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(64)
        .thread_keep_alive(std::time::Duration::from_secs(15))
        .enable_all()
        .build()?;
    rt.block_on(zing_cli::run_from_env())
}
