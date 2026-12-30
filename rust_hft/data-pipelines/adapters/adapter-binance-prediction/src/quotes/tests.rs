use super::*;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const YES: &str = "11001100110011001100110011001100110011001100110011001100110011001100110011001";
const NO: &str = "223344";

fn detail() -> Value {
    json!({"marketTopicId": 42, "vendor": "PREDICT_FUN", "title": "Topic",
        "markets": [{"marketId": 7, "title": "First", "tradingStatus": "CANCEL_ONLY",
            "outcomes": [{"name":"YES","tokenId": "77"}]},
            {"marketId": 9, "title": "Second", "tradingStatus": "OPEN",
            "outcomes": [{"name":"YES","tokenId": YES}, {"name":"NO","tokenId": NO}]}]})
}

fn book(token: &str, name: &str, bid: &str, ask: &str) -> Value {
    json!({"tokenId":token, "outcome":name,"timestamp":1_748_131_800_000_i64,
        "bids":[{"price":bid,"size":"51.250000000000000009"}],"asks":[{"price":ask,"size":"30.20"}]})
}

async fn reader(responses: Vec<(u16, Value)>) -> (PredictionMarketReader, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let serve = async move {
        let mut paths = vec![];
        for (status, body) in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut headers = BufReader::new(&mut socket).lines();
            let line = headers.next_line().await.unwrap().unwrap();
            assert!(line.starts_with("GET /sapi/v1/w3w/wallet/prediction/"));
            assert!(line.contains("timestamp=") && line.contains("signature="));
            let mut signed = false;
            while let Some(header) = headers.next_line().await.unwrap() {
                if header.is_empty() {
                    break;
                }
                signed |= header.eq_ignore_ascii_case("x-mbx-apikey: test-key");
            }
            assert!(signed);
            paths.push(line);
            let body = body.to_string();
            let response = format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        paths
    };
    let server = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(10), serve)
            .await
            .expect("timed out waiting for the expected prediction GETs")
    });
    let api = rest_api("test-key".into(), "test-secret".into(), url, 2_000).unwrap();
    (PredictionMarketReader { api }, server)
}

#[tokio::test]
async fn signed_discovery_and_selected_books_keep_each_token_and_its_own_price() {
    let list = json!({"marketTopics":[{"marketTopicId":42,"title":"Topic","markets":[{}]}],
        "hasMore":true, "offset":20});
    let (client, server) = reader(vec![
        (200, list),
        (200, detail()),
        (200, detail()),
        (200, book(YES, "YES", "0.51", "0.52")),
        (200, book(NO, "NO", "0.43", "0.45")),
    ])
    .await;
    let page = client.list(20).await.unwrap();
    assert_eq!(page["marketTopics"][0]["marketTopicId"], 42);
    assert_eq!(page["hasMore"], true);
    let topic = client.detail(42).await.unwrap();
    assert_eq!(topic["markets"][0]["tradingStatus"], "CANCEL_ONLY");
    assert_eq!(topic["markets"][1]["outcomes"][0]["tokenId"], YES);
    let result = client.books(42, 9).await.unwrap();
    assert_eq!(result["books"][0]["bids"][0]["price"], "0.51");
    assert_eq!(result["books"][1]["asks"][0]["price"], "0.45");
    assert_eq!(
        result["books"][1]["bids"][0]["quantity"],
        "51.250000000000000009"
    );
    assert_eq!(
        result["books"][0]["timestamp_us"],
        1_748_131_800_000_000_i64
    );
    assert_eq!(
        result["symbol_catalog"][0],
        format!("{YES}@BINANCE_PREDICTION")
    );
    let config: Vec<PredictionOutcomeConfig> =
        serde_json::from_value(result["data_config"]["outcomes"].clone()).unwrap();
    assert_eq!(config.len(), 2);
    assert_eq!(config[1].token_id, NO);
    assert_eq!(config[1].market_id, 9);
    assert_eq!(config[1].vendor, "predict_fun");
    let paths = server.await.unwrap();
    assert!(paths[0].contains("/market/list?limit=20&offset=20&"));
    for path in &paths[1..3] {
        assert!(path.contains("/market/detail?marketTopicId=42&"));
    }
    for (path, token) in paths[3..].iter().zip([YES, NO]) {
        assert!(path.contains("/order-book?marketId=9&"));
        assert!(path.contains(&format!("&tokenId={token}&vendor=predict_fun&")));
    }
}

#[tokio::test]
async fn missing_and_ambiguous_identities_fail_before_any_book_request() {
    let mut duplicate_market = detail();
    duplicate_market["markets"][0]["marketId"] = json!(9);
    let mut duplicate_token = detail();
    duplicate_token["markets"][0]["outcomes"][0]["tokenId"] = json!(YES);
    let mut missing_token = detail();
    missing_token["markets"][1]["outcomes"][0]["tokenId"] = Value::Null;
    for (data, topic, market) in [
        (detail(), 41, 9),
        (detail(), 42, 8),
        (duplicate_market, 42, 9),
        (duplicate_token, 42, 9),
        (missing_token, 42, 9),
    ] {
        let (client, server) = reader(vec![(200, data)]).await;
        assert!(matches!(
            client.books(topic, market).await,
            Err(HftError::Parse(_))
        ));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn incomplete_or_misattributed_books_never_yield_a_partial_result() {
    let valid = book(NO, "NO", "0.43", "0.45");
    for (key, value) in [
        ("tokenId", json!(YES)),
        ("tokenId", Value::Null),
        ("outcome", json!("YES")),
        ("timestamp", json!(0)),
        ("bids", json!([])),
        ("asks", json!([{"price":"0.45","size":"0"}])),
        ("asks", json!([{"price":"signature=sensitive","size":"3"}])),
    ] {
        let mut invalid = valid.clone();
        invalid[key] = value;
        let (client, server) = reader(vec![
            (200, detail()),
            (200, book(YES, "YES", "0.51", "0.52")),
            (200, invalid),
        ])
        .await;
        let error = client.books(42, 9).await.unwrap_err();
        assert!(matches!(error, HftError::Parse(_)));
        assert!(!error.to_string().contains("sensitive"));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn api_denial_preserves_only_the_code_and_safe_diagnostics() {
    let body = json!({"code":-2015,"msg":"test-key test-secret signature=sensitive"});
    for status in [400, 401] {
        let (client, server) = reader(vec![(status, body.clone())]).await;
        let error = client.list(0).await.unwrap_err();
        assert!(matches!(error, HftError::Authentication(_)));
        let message = error.to_string();
        assert!(message.contains("-2015") && message.contains("IP restrictions"));
        assert!(
            !message.contains("test-")
                && !message.contains("signature")
                && !message.contains("sensitive")
        );
        server.await.unwrap();
    }
}
