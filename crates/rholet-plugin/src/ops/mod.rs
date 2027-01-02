mod fs;
mod http;
mod process;
mod resources;
mod utf8;

use crate::error::OpResult;
use resources::parse;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

pub use resources::Resources;

impl Resources {
    pub async fn call(&self, op: &str, args: Value) -> Result<OpResult, Value> {
        Ok(match op {
            "timer.sleep" => sleep(args).await,
            "http.request" => self.http_request(args).await,
            "http.read" => self.http_read(args).await,
            "process.spawn" => self.process_spawn(args),
            "process.read" => self.process_read(args).await,
            "process.write" => self.process_write(args).await,
            "process.close_stdin" => self.process_close_stdin(args).await,
            "process.kill" => self.process_kill(args),
            _ if op.starts_with("fs.") => fs::call(self.cwd(), op, args).await,
            _ => return Err(args),
        })
    }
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
