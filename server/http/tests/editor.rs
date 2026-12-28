//! A real loopback editor. Saving and copying voices never need model files.
use super::*;
use boubou_runtime::{assets, voices};
use std::os::unix::fs::PermissionsExt;

#[test]
fn editor_accepts_only_its_browser_and_keeps_consented_files_private() -> Result<()> {
    let cache = cache();
    let folder = cache.join("library");
    fs::create_dir_all(&cache)?;
    let stopped = AtomicBool::new(false);
    edit_voices(&cache, &folder, &stopped, |link| {
        let (url, key) = link.split_once('#').unwrap();
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?;
        let page = client.get(url).send()?;
        assert_eq!(page.status(), 200);
        assert_eq!(page.headers()["Cache-Control"], "no-store");
        assert!(!page.text()?.contains(key));
        let voices = || client.get(format!("{url}voices"));
        for denied in [
            voices(),
            voices().bearer_auth(key).header("Host", "elsewhere"),
            voices()
                .bearer_auth(key)
                .header("Origin", "https://example.com"),
            voices().header("Sec-WebSocket-Protocol", format!("{KEY_PROTOCOL}{key}")),
        ] {
            assert_eq!(denied.send()?.status(), 403);
        }
        let public = client
            .get(format!("{url}v1/models"))
            .bearer_auth(key)
            .send()?;
        assert_eq!(public.status(), 404);

        let post = |path: &str, body| {
            client
                .post(format!("{url}{path}"))
                .bearer_auth(key)
                .header("Content-Type", "multipart/form-data; boundary=x")
                .body(body)
                .send()
        };
        let mut wav = silence(24_000, 3);
        fs::write(folder.join("silence.wav"), &wav)?;
        let listing = voices().bearer_auth(key).send()?.text()?;
        assert!(listing.contains("silence.wav"));
        assert!(!folder.join("silence.json").exists());
        for sample in wav[44..].as_chunks_mut::<4>().0 {
            sample.copy_from_slice(&[0, 10, 0, 20]);
        }
        let take = |name: &str, consent: &str, language: &str, replace: Option<&str>| {
            let mut fields = vec![
                ("name", name),
                ("text", " Sample   words. "),
                ("language", language),
                ("consent", consent),
            ];
            if let Some(revision) = replace {
                fields.push(("replace", revision));
            }
            multipart("audio", &fields, &wav)
        };
        let save = |name: &str, consent: &str, language: &str| take(name, consent, language, None);
        for rejected in [save("tone", "no", "en"), save("../tone", "yes", "en")] {
            assert_eq!(post("voices", rejected)?.status(), 400);
        }
        for path in ["check", "takes", "voices"] {
            let rejected = post(path, save("tone", "yes", "la"))?;
            assert_eq!(rejected.status(), 400);
            assert!(rejected.text()?.contains("supports this language"));
        }
        assert!(!folder.join("tone.wav").exists());
        assert_eq!(post("voices", save("tone", "yes", "en"))?.status(), 200);
        let revision = || -> Result<String> {
            let list: serde_json::Value =
                serde_json::from_str(&voices().bearer_auth(key).send()?.text()?)?;
            Ok(list["voices"][0]["revision"].as_str().unwrap().into())
        };
        let first = revision()?;
        let relabel = client
            .post(format!("{url}voices/tone/language"))
            .bearer_auth(key)
            .body(serde_json::json!({"language":"fo","revision":first}).to_string())
            .send()?;
        assert_eq!(relabel.status(), 400);
        assert!(relabel.text()?.contains("supports this language"));
        let recording = fs::read(folder.join("tone.wav"))?;
        let words: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join("tone.json"))?)?;
        assert_eq!(words["text"], "Sample words.");
        assert_eq!(words["language"], "en");
        assert_eq!(words["sha256"], assets::sha256(&recording[..])?);
        for file in ["tone.json", "tone.wav"] {
            assert_eq!(
                fs::metadata(folder.join(file))?.permissions().mode() & 0o777,
                0o600
            );
        }
        // An unseen, stale or unconfirmed pair must survive a save using its name.
        let replace = || take("tone", "yes", "zh", Some(&first));
        assert_eq!(post("voices", save("tone", "yes", "zh"))?.status(), 400);
        assert_eq!(post("voices", replace())?.status(), 200);
        assert_eq!(voices::scan(&folder).voices[0].language, "zh");
        assert_eq!(post("voices", replace())?.status(), 400);
        let stale = serde_json::json!({"revision": first, "language":"en"});
        for request in [
            client.delete(format!("{url}voices/tone")),
            client.post(format!("{url}voices/tone/language")),
        ] {
            let refused = request.bearer_auth(key).body(stale.to_string()).send()?;
            assert_eq!(refused.status(), 400);
            assert!(refused.text()?.contains("voice changed"));
        }
        assert_eq!(voices::scan(&folder).voices[0].language, "zh");
        for invalid in [r#"{"language":"la","text":"Words"}"#, "{"] {
            fs::write(folder.join("tone.json"), invalid)?;
            for request in [save("tone", "yes", "en"), replace()] {
                assert_eq!(post("voices", request)?.status(), 400);
            }
            assert_eq!(fs::read_to_string(folder.join("tone.json"))?, invalid);
            assert_eq!(fs::read(folder.join("tone.wav"))?, recording);
        }
        fs::write(folder.join("tone.json"), words.to_string())?;
        let zip = client
            .get(format!("{url}export?name="))
            .bearer_auth(key)
            .send()?;
        assert_eq!(zip.headers()["Content-Type"], "application/zip");
        let deleted = client
            .delete(format!("{url}voices/tone"))
            .bearer_auth(key)
            .body(serde_json::json!({"revision":revision()?}).to_string())
            .send()?;
        assert_eq!(deleted.status(), 204);
        assert!(voices::scan(&folder).voices.is_empty());
        assert_eq!(
            post("import", multipart("archive", &[], &zip.bytes()?))?.status(),
            200
        );
        assert_eq!(fs::read(folder.join("tone.wav"))?, recording);
        stopped.store(true, Ordering::SeqCst);
        Ok(())
    })?;
    fs::remove_dir_all(cache)?;
    Ok(())
}
