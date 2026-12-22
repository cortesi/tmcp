//! An MCP client that starts the `weather_server` example and calls its tool.
//!
//! Usage:
//!   cargo build --example weather_server
//!   cargo run --example weather_client -- target/debug/examples/weather_server

use std::env;

use serde::Deserialize;
use serde_json::json;
use tmcp::{Client, Error, Result};
use tokio::process::Command;

/// The part of the tool result that this client reads.
#[derive(Deserialize)]
struct Weather {
    /// Temperature in degrees Celsius.
    temperature_c: f64,
}

#[tokio::main]
async fn main() -> Result<()> {
    let server = env::args()
        .nth(1)
        .ok_or_else(|| Error::InvalidConfiguration("give the path of the server".into()))?;

    let mut client = Client::new("weather-client", "0.1.0");
    let mut spawned = client.connect_process(Command::new(server)).await?;

    for tool in client.list_tools(None).await?.tools {
        println!("{}: {}", tool.name, tool.description.unwrap_or_default());
    }

    // The arguments are any value that serializes to a JSON object.
    let call = client.call_tool("get_weather", json!({ "city": "Dunedin" }));
    let weather: Weather = call.structured().await?;
    println!("Dunedin: {} °C", weather.temperature_c);

    client.disconnect().await;
    spawned.process.wait().await?;
    Ok(())
}
