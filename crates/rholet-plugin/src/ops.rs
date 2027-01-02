mod fs;
mod http;
mod process;
pub mod resources;
mod utf8;

use crate::error::OpResult;
use resources::{Resources, parse};
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

pub async fn call(resources: &Resources, op: &str, args: Value) -> Result<OpResult, Value> {
    Ok(match op {
        "timer.sleep" => sleep(args).await,
        "http.request" => http::request(resources, args).await,
        "http.read" => http::read(resources, args).await,
        "process.spawn" => process::spawn(resources, args),
        "process.read" => process::read(resources, args).await,
        "process.write" => process::write(resources, args).await,
        "process.close_stdin" => process::close_stdin(resources, args).await,
        "process.kill" => process::kill(resources, args),
        _ if op.starts_with("fs.") => fs::call(resources.cwd(), op, args).await,
        _ => return Err(args),
    })
}

async fn sleep(args: Value) -> OpResult {
    #[derive(Deserialize)]
    struct Args {
        ms: f64,
    }
    let ms = parse::<Args>(args)?.ms.clamp(0.0, u32::MAX as f64);
    tokio::time::sleep(Duration::from_millis(ms as u64)).await;
    Ok(Value::Null)
}
