//! Read Binance Prediction market metadata and token-specific REST books, without execution.
use adapter_binance_prediction_data::PredictionMarketReader;
use hft_core::{HftError, HftResult};
use std::{env, process::ExitCode};

const USAGE: &str =
    "Usage: binance-prediction-quotes [list [OFFSET] | detail TOPIC_ID | books TOPIC_ID MARKET_ID]";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let Ok(args) = env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
    else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };
    if matches!(args.as_slice(), [flag] if flag == "--help" || flag == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(&args).await {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: &[String]) -> HftResult<serde_json::Value> {
    let client = || {
        PredictionMarketReader::production(
            env::var("BINANCE_PREDICTION_API_KEY").unwrap_or_default(),
            env::var("BINANCE_PREDICTION_API_SECRET").unwrap_or_default(),
        )
    };
    let usage = || HftError::Config(USAGE.into());
    match args {
        [] => client()?.list(0).await,
        [action] if action == "list" => client()?.list(0).await,
        [action, offset] if action == "list" => {
            let offset = offset.parse().map_err(|_| usage())?;
            client()?.list(offset).await
        }
        [action, topic] if action == "detail" => {
            let topic = topic.parse().map_err(|_| usage())?;
            client()?.detail(topic).await
        }
        [action, topic, market] if action == "books" => {
            let topic = topic.parse().map_err(|_| usage())?;
            let market = market.parse().map_err(|_| usage())?;
            client()?.books(topic, market).await
        }
        _ => Err(usage()),
    }
}
