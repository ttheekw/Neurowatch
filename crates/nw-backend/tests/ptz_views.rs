//! Saving a view on a camera that puts it over another one, or that stores
//! the name and answers with an error: the answer says so.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use nw_backend::events::EventHub;
use nw_backend::ptz::PtzService;
use nw_core::camera::{CameraConfig, OnvifEndpoint};
use serde_json::{json, Value};

type Views = Arc<Mutex<BTreeMap<String, String>>>;

fn between<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let rest = &text[text.find(&format!("{name}>"))? + name.len() + 1..];
    Some(&rest[..rest.find("</")?])
}

/// A camera with the views `held`. A new one always goes to place 2, and an
/// update stores the name and is refused, as when it already points there.
fn camera(held: &[(&str, &str)]) -> (CameraConfig, Views) {
    let views: Views = Arc::new(Mutex::new(
        held.iter()
            .map(|(token, name)| (token.to_string(), name.to_string()))
            .collect(),
    ));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::clone(&views);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let (mut data, mut buf) = (Vec::new(), [0; 8192]);
            let request = loop {
                let Ok(n @ 1..) = stream.read(&mut buf) else {
                    break String::new();
                };
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data).into_owned();
                if text.contains("Envelope>") && text.trim_end().ends_with("Envelope>") {
                    break text;
                }
            };
            let mut views = shared.lock().unwrap();
            let says = |action: &str| request.contains(&format!(":{action}"));
            let (status, answer) = if says("GetCapabilities") {
                (200, format!("<Capabilities><Media><XAddr>http://127.0.0.1:{port}/media</XAddr></Media><PTZ><XAddr>http://127.0.0.1:{port}/ptz</XAddr></PTZ></Capabilities>"))
            } else if says("GetProfiles") {
                (200, "<Profiles token='main'><PTZConfiguration token='cfg'><NodeToken>node</NodeToken></PTZConfiguration></Profiles>".into())
            } else if says("GetNode") {
                (200, "<Node><HomeSupported>false</HomeSupported><MaximumNumberOfPresets>12</MaximumNumberOfPresets></Node>".into())
            } else if says("GetPresets") {
                let list: String = views
                    .iter()
                    .map(|(t, n)| format!("<Preset token=\"{t}\"><Name>{n}</Name></Preset>"))
                    .collect();
                (200, list)
            } else if says("SetPreset") {
                let name = between(&request, "PresetName").unwrap_or("").to_owned();
                match between(&request, "PresetToken") {
                    None => {
                        views.insert("2".into(), name);
                        (200, "<PresetToken>2</PresetToken>".into())
                    }
                    Some(token) => {
                        if let Some(view) = views.get_mut(token) {
                            *view = name;
                        }
                        (
                            500,
                            "<s:Fault><s:Reason>refused</s:Reason></s:Fault>".into(),
                        )
                    }
                }
            } else {
                (200, "<Done/>".into())
            };
            drop(views);
            let body = format!("<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\"><s:Body><Answer>{answer}</Answer></s:Body></s:Envelope>");
            let _ = write!(stream, "HTTP/1.1 {status} OK\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    let mut camera = CameraConfig::new("Cam", "rtsp://127.0.0.1/cam");
    camera.onvif = Some(OnvifEndpoint {
        device_url: format!("http://127.0.0.1:{port}/device"),
        events_url: None,
        ptz_url: None,
        allow_password_text: false,
    });
    (camera, views)
}

async fn save(camera: &CameraConfig, params: Value) -> Result<Value, String> {
    let db = nw_backend::db::connection::open_in_memory().unwrap();
    let hub = Arc::new(EventHub::new(Arc::new(Mutex::new(db))));
    PtzService::default()
        .execute(camera, hub, "ptz.save_preset", &params)
        .await
        .map_err(|error| error.to_string())
}

#[tokio::test]
async fn a_new_view_says_which_one_the_camera_put_it_over() {
    let (cam, views) = camera(&[("2", "Gate"), ("3", "Centre")]);
    let answer = save(&cam, json!({"name": "Door"})).await.unwrap();
    assert_eq!(
        answer,
        json!({"ok": true, "token": "2", "replaced": "Gate"})
    );
    assert_eq!(views.lock().unwrap()["2"], "Door");

    let (cam, _) = camera(&[("3", "Centre")]);
    let answer = save(&cam, json!({"name": "Door"})).await.unwrap();
    assert_eq!(answer, json!({"ok": true, "token": "2", "replaced": null}));
}

#[tokio::test]
async fn an_update_answered_with_an_error_is_checked_against_the_cameras_list() {
    let (cam, _) = camera(&[("3", "Centre")]);
    let answer = save(&cam, json!({"name": "Yard", "token": "3"})).await;
    assert_eq!(
        answer.unwrap(),
        json!({"ok": true, "token": "3", "position_refused": true})
    );
    // Not in the list afterwards: nothing was stored, and that is an error.
    assert!(save(&cam, json!({"name": "Yard", "token": "9"}))
        .await
        .is_err());
}
