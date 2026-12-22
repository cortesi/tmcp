//! An MCP server with one tool, over standard input and output.
//!
//! The `weather_client` example starts this server.

use tmcp::{Result, Server, ToolError, ToolResult, mcp_server, tool_params, tool_result};

/// The arguments of the weather tool. The doc comments of the fields go into
/// the input schema.
#[tool_params]
struct WeatherParams {
    /// City name to query.
    city: String,
}

/// The structured result of the weather tool.
#[tool_result]
struct Weather {
    /// Temperature in degrees Celsius.
    temperature_c: f64,
    /// Human-readable conditions.
    conditions: String,
}

/// The server. The factory in `main` makes one for each connection.
#[derive(Default)]
struct WeatherServer;

/// Reports the weather of a few cities.
#[mcp_server]
impl WeatherServer {
    /// Get the current weather of a city.
    #[tool(read_only)]
    async fn get_weather(&self, params: WeatherParams) -> ToolResult<Weather> {
        match params.city.as_str() {
            "Dunedin" => Ok(Weather {
                temperature_c: 11.5,
                conditions: "Partly cloudy".to_owned(),
            }),
            city => Err(ToolError::new(format!("no weather station in {city}"))),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    Server::new(WeatherServer::default).serve_stdio().await
}
