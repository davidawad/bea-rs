use bea::Client;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::new(key(bea::API_KEY_ENV)?)?.with_cache_dir("./bea-cache");
    let observation = client.get_data("CAINC1", "3", "00000", "LAST5")?;
    println!("{} {}", observation.year, observation.value);
    Ok(())
}

/// `name` from the environment.
fn key(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|why| format!("{name}: {why}"))
}
