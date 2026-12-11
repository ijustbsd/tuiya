use super::*;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

// Capture the real HTTP requests, without account credentials or an audio device.
async fn receive_requests(listener: TcpListener) -> Vec<(String, Value)> {
    let mut requests = Vec::new();
    let mut refused = false;
    for _ in 0..4 {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        let path = line.split_whitespace().nth(1).unwrap().to_owned();
        let mut size = 0;
        loop {
            line.clear();
            stream.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("content-length")
            {
                size = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; size];
        stream.read_exact(&mut body).await.unwrap();
        let status = if path.ends_with("/tracks") && !refused {
            refused = true;
            "400 Bad Request"
        } else {
            "200 OK"
        };
        requests.push((path, serde_json::from_slice(&body).unwrap()));
        let response = r#"{"result":{"sequence":[]}}"#;
        stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).as_bytes()).await.unwrap();
    }
    requests
}

fn receive_batch(app: &mut App, id: &str, batch: &str, track: usize) {
    app.on_message(Message::Wave {
        generation: 0,
        result: Ok(WaveBatch {
            session_id: Some(id.into()),
            batch_id: Some(batch.into()),
            tracks: vec![wave_track(track)],
        }),
    });
}

fn play(app: &mut App, index: usize) {
    let track = app.wave.tracks[index].clone();
    app.wave_track_started(&track, index);
    app.playing = Some(Playing {
        track,
        tab: Tab::Wave,
        index,
        started_at: Some(wave::timestamp()),
        epoch: 0,
    });
}

#[tokio::test]
async fn prefetched_batches_and_failed_refills_keep_the_original_playback_events() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = test_app();
        app.api = Arc::new(Client::for_test_at(&format!(
            "http://{}",
            listener.local_addr().unwrap()
        )));
        let server = tokio::spawn(receive_requests(listener));
        receive_batch(&mut app, "session", "A", 1);
        play(&mut app, 0);
        // B arrives before A ends. Repeated sessionId is not another radioStarted.
        receive_batch(&mut app, "session", "B", 2);
        app.finish_playing(ChangeReason::Finish);
        app.request_more_wave(0);
        let message = app.rx.recv().await.unwrap();
        assert!(matches!(&message, Message::Wave { result: Err(_), .. }));
        app.on_message(message);
        play(&mut app, 1);
        app.finish_playing(ChangeReason::Skip);
        app.request_more_wave(1);
        let message = app.rx.recv().await.unwrap();
        assert!(matches!(&message, Message::Wave { result: Ok(_), .. }));
        app.on_message(message);
        assert!(app.wave_feedbacks.is_empty());

        let requests = server.await.unwrap();
        let tracks: Vec<_> = requests
            .iter()
            .filter(|(path, _)| path == "/rotor/session/session/tracks")
            .map(|(_, body)| body)
            .collect();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[1]["queue"], serde_json::json!(["1:7", "2:7"]));
        let session = &tracks[1]["sessions"][0];
        assert_eq!(session["sessionId"], "session");
        assert_eq!(session["seeds"][0], "user:onyourwave");
        let events = session["feedbacks"].as_array().unwrap();
        assert_eq!(events.len(), 5);
        assert_eq!(
            &events[..3],
            tracks[0]["sessions"][0]["feedbacks"].as_array().unwrap()
        );
        assert_eq!(events[0]["event"]["type"], "radioStarted");
        for (i, batch, track, kind) in [
            (1, "A", "1:7", "trackStarted"),
            (2, "A", "1:7", "trackFinished"),
            (3, "B", "2:7", "trackStarted"),
            (4, "B", "2:7", "skip"),
        ] {
            assert_eq!(events[i]["batchId"], batch);
            assert_eq!(events[i]["from"], wave::FROM);
            let event = &events[i]["event"];
            assert_eq!(event["type"], kind);
            assert_eq!(event["trackId"], track);
            let ts = event["timestamp"].as_str().unwrap();
            assert!(ts.ends_with('Z') && ts.len() == 24);
        }
        assert_eq!(events[2]["event"]["trackLengthSeconds"], 60.0);
        let plays: Vec<_> = requests
            .iter()
            .filter(|(path, _)| path.starts_with("/plays?clientNow="))
            .map(|(_, body)| &body["plays"][0])
            .collect();
        assert_eq!(plays.len(), 2);
        for (id, batch, reason) in [("1", "A", "finish"), ("2", "B", "skip")] {
            let p = plays.iter().find(|p| p["trackId"] == id).unwrap();
            assert_eq!(p["albumId"], "7");
            assert_eq!(p["batchId"], batch);
            assert_eq!(p["radioSessionId"], "session");
            assert_eq!(p["changeReason"], reason);
        }
    })
    .await
    .unwrap();
}
