//! The Decisions client against a local mock HTTP server.

use serde_json::{Value, json};
use t3voice_core::{Answer, Choice, Decider, Error, Question};
use t3voice_live::OpenAiDecider;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const KEY: &str = "test-key-not-real";

async fn read_request(stream: &mut TcpStream) -> (String, Value) {
    let mut data = Vec::new();
    loop {
        stream.read_buf(&mut data).await.unwrap();
        let text = String::from_utf8_lossy(&data);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let head = head.to_lowercase();
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        if body.len() >= length {
            return (head, serde_json::from_str(body).unwrap());
        }
    }
}

/// Answers the given responses in order, all on one connection.
async fn serve(responses: Vec<(u16, Value)>) -> (OpenAiDecider, JoinHandle<Vec<(String, Value)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut requests = Vec::new();
        for (status, body) in responses {
            requests.push(read_request(&mut stream).await);
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    (OpenAiDecider::new(KEY.into(), base), server)
}

fn predicate() -> Question {
    Question::Predicate {
        name: "wants_thread".into(),
        instructions: "Wil de gebruiker een nieuwe thread?".into(),
    }
}

fn choice() -> Question {
    Question::Choice {
        name: "project".into(),
        instructions: "Welk project?".into(),
        choices: vec![
            Choice::new("voice", "De spraakapp."),
            Choice {
                value: "other".into(),
                description: None,
            },
        ],
    }
}

#[tokio::test]
async fn predicate_and_choice_over_one_reused_connection() {
    let (decider, server) = serve(vec![
        (
            200,
            json!({ "answers": [
                { "type": "predicate", "name": "wants_thread", "probability": 0.92 },
                {
                    "type": "choice", "name": "project", "choice": "voice", "confidence": 0.93,
                    "probabilities": [
                        { "value": "voice", "probability": 0.95 },
                        { "value": "other", "probability": 0.05 },
                    ],
                },
            ]}),
        ),
        (
            200,
            json!({ "answers": [
                { "type": "predicate", "name": "wants_thread", "probability": 0.1 },
            ]}),
        ),
    ])
    .await;
    let answers = decider
        .decide("Start een thread.", &[predicate(), choice()])
        .await
        .unwrap();
    assert_eq!(
        answers,
        [
            Answer::Predicate {
                name: "wants_thread".into(),
                probability: 0.92,
            },
            Answer::Choice {
                name: "project".into(),
                choice: "voice".into(),
                confidence: Some(0.93),
            },
        ]
    );
    decider.decide("Nog iets", &[predicate()]).await.unwrap();

    let requests = server.await.unwrap();
    let (head, body) = &requests[0];
    assert!(head.starts_with("post /v1/decisions http/1.1"));
    assert!(head.contains(&format!("authorization: bearer {KEY}")));
    assert_eq!(
        *body,
        json!({
            "model": "gpt-6-luna",
            "input": "Start een thread.",
            "questions": [
                {
                    "type": "predicate", "name": "wants_thread",
                    "instructions": "Wil de gebruiker een nieuwe thread?",
                },
                {
                    "type": "choice", "name": "project", "instructions": "Welk project?",
                    "choices": [
                        { "value": "voice", "description": "De spraakapp." },
                        { "value": "other" },
                    ],
                },
            ],
        })
    );
}

#[tokio::test]
async fn error_responses_are_mapped_without_echoing_the_body() {
    let error = |code: &str| json!({ "error": { "code": code, "type": "x", "message": format!("Bad key {KEY}") } });
    let (decider, _server) = serve(vec![
        (401, error("invalid_api_key")),
        (429, error("rate_limit_exceeded")),
        (200, json!({ "unexpected": true })),
    ])
    .await;
    let mut errors = Vec::new();
    for _ in 0..3 {
        errors.push(decider.decide("x", &[predicate()]).await.unwrap_err());
    }
    assert!(matches!(&errors[0], Error::AuthRequired(m) if m.contains("invalid_api_key")));
    assert!(matches!(&errors[1], Error::Other(m) if m.contains("429")));
    assert!(matches!(&errors[2], Error::Protocol(_)));
    assert!(errors.iter().all(|e| !e.to_string().contains(KEY)));
}
