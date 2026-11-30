fn main() {
    if let Err(err) = zing_nmh::relay::run_stdio_host() {
        eprintln!("zing-nmh fatal error: {err}");
        std::process::exit(1);
    }
}
