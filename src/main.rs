//! Standalone Loopvault server. Settings come from the environment or a .env file.

#[tokio::main]
async fn main() {
    if let Err(e) = loopvault::serve(loopvault::ServerConfig::from_env()).await {
        eprintln!("Loopvault server stopped: {e}");
        std::process::exit(1);
    }
}
