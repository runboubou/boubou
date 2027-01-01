use super::*;

#[test]
fn only_a_fresh_empty_leave_can_withdraw_outstanding_work() {
    let mut c = Client::open(json!({"llm":LLM}));
    let path = c.game.folder.join("to_boubou.txt");
    let request = json!({"seq":1,"type":"reply","response":{"user_text":"continue"}});
    c.write(std::slice::from_ref(&request));
    c.game.wait().unwrap();
    assert_eq!(c.game.binding.as_ref().unwrap().pending.len(), 1);
    let leave = json!({"paused":true,"leave":true});
    let next = c.publication + 1;
    for (host, publication, records) in [
        ("other", next, vec![]),
        (&c.host, c.publication, vec![]),
        (&c.host, next, vec![request]),
    ] {
        fs::write(&path, frame("L", publication, host, 0, 0, &leave, &records)).unwrap();
        c.game.wait().unwrap();
        assert!(c.game.linked());
    }
    fs::write(path, frame("L", next, &c.host, 0, 0, &leave, &[])).unwrap();
    c.game.wait().unwrap();
    assert!(c.game.binding.is_none());
}

#[test]
fn same_size_rewrites_arrive_but_torn_or_old_frames_and_rereads_do_not_renew_authority() {
    let mut c = Client::open(json!({"stt":STT}));
    c.arm();
    let path = c.game.folder.join("to_boubou.txt");
    let first = fs::read_to_string(&path).unwrap();
    let stamp = fs::metadata(&path).unwrap().modified().unwrap();
    c.state["input"] = 2.into();
    let changed = frame("L", c.publication + 1, &c.host, 0, 0, &c.state, &[]);
    assert_eq!(changed.len(), first.len());
    let old = c.game.binding.as_ref().unwrap().heard;
    for text in [&changed[..30], &changed[..changed.len() - 1], &first] {
        fs::write(&path, text).unwrap();
        c.step();
        assert_eq!(c.game.binding.as_ref().unwrap().heard, old);
    }
    fs::write(&path, changed).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
    let mail = c.step();
    assert_eq!(mail["state"]["input"], 2);
    assert_eq!(mail["state"]["armed"], false);
    let heard = c.game.binding.as_ref().unwrap().heard;
    fs::write(&path, first).unwrap();
    c.step();
    assert_eq!(c.game.binding.as_ref().unwrap().heard, heard);
    assert_eq!(read(&c.game)["state"]["input"], 2);
    c.game.binding.as_mut().unwrap().heard = Instant::now() - SILENT;
    assert_eq!(c.step()["state"]["status"], "reset");
    assert!(!c.game.linked());
}

#[test]
fn a_missed_pause_or_consent_loss_fences_the_hold_without_stopping_independent_work() {
    let mut c = Client::open(json!({"stt":STT,"llm":LLM,"tts":TTS}));
    c.arm();
    c.hold(1, 30);
    let old = c.state["grant"].clone();
    c.state["input"] = 3.into();
    c.state.as_object_mut().unwrap().remove("grant");
    c.write(&[]);
    let mail = c.step();
    assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
    assert_ne!(mail["state"]["grant"], old);
    assert!(c.game.take_key_reset());
    assert!(!c.game.takes_speech());
    assert!(matches!(
        c.game.key_refusal(None, Instant::now(), None),
        crate::trace::Refusal::Unarmed
    ));
    c.game.commit(&c.player.session, vec![1; 4800]).unwrap();
    assert!(c.player.jobs.next().is_none());
    c.arm();
    c.game.offer_desktop_voice(|_| false);
    assert!(c.game.take_key_reset());
    assert!(!c.game.takes_speech());
    let mail = c.send(json!({"type":"reply","seq":2,"response":{"user_text":"Type instead."}}));
    assert_eq!(mail["state"]["voice"], false);
    assert_eq!(mail["state"]["ready"], true);
    assert!(matches!(c.player.job().1, Work::Count(_)));
    let cuts = c.player.cuts;
    c.state["paused"] = true.into();
    c.state["input"] = 4.into();
    c.write(&[]);
    c.step();
    assert_eq!(c.player.cuts, cuts);
}

// Acknowledging a batch can precede dispatch when a tick uses its time budget.
fn finish_batch(c: &mut Client, mut mail: Value) -> Value {
    let until = Instant::now() + WAIT;
    while !c.game.binding.as_ref().unwrap().pending.is_empty() {
        assert!(Instant::now() < until);
        mail = c.step();
    }
    mail
}

#[test]
fn stop_precedes_every_unseen_record_and_the_original_press_cannot_be_rebound() {
    let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
    c.arm();
    let mut batch = vec![json!({"seq":1,"type":"record","user_text":"Keep this."})];
    for n in 2..=6 {
        batch.push(json!({"seq":n,"type":"reply","response":{"user_text":"retired"}}));
    }
    batch.push(c.report(7, 40, 100));
    c.cut = 5;
    c.write(&batch);
    c.cut = 7;
    batch.push(c.report(8, 300, 420));
    batch.push(json!({"seq":9,"type":"reply","source":7,"response":{"user_text":"late"}}));
    c.write(&batch);
    let mail = c.step();
    assert_eq!(mail["cut"], 7);
    assert_eq!(mail["through"], 9);
    let mail = finish_batch(&mut c, mail);
    for n in 2..=7 {
        assert_eq!(record(&mail, n, "done")["status"], "cancelled");
    }
    assert_eq!(record(&mail, 9, "done")["code"], "stale_source");
    let edge = c.sample.unwrap().before + Duration::from_millis(350);
    assert!(c.game.claim_talk_key(Some(edge), edge, None).is_some());
    assert!(c.game.accept_press(&mut c.player).unwrap());
    assert_eq!(c.game.binding.as_ref().unwrap().voice.held, Some(8));
    let recorded = record(&c.count(), 1, "recorded");
    assert!(recorded["position"].is_string());
    assert!(c.player.jobs.next().is_none());
    c.game.unspoken();
    assert_eq!(record(&c.step(), 8, "done")["status"], "cancelled");
}

#[test]
fn stop_cannot_retarget_a_bare_reply_across_the_two_queues() {
    for order in ["session", "file", "stale_source", "coalesced", "record"] {
        let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
        c.arm();
        c.hold(1, 30);
        c.transcribe("Older.");
        let keep = json!({"seq":2,"type":"record","user_text":"Keep this."});
        if !matches!(order, "coalesced" | "record") {
            c.send(keep.clone());
        }
        let mut words = json!({"seq":3,"type":"reply","response":{"user_text":"Newer."}});
        let bare = json!({"seq":4,"type":"reply","response":{}});
        if order == "session" {
            c.send(words);
            c.cut = 3;
            c.send(bare);
        } else {
            if order == "record" {
                words = json!({"seq":3,"type":"record","source":1,"user_text":"Newer."});
            } else if matches!(order, "stale_source" | "coalesced") {
                words["source"] = 1.into();
            }
            c.cut = 3;
            c.write(&[keep, words, bare]);
            c.step();
        }
        let mail = c.count();
        let saved = record(&mail, 2, "recorded");
        let stopped = record(&mail, 3, "done");
        if order == "record" {
            assert_eq!(stopped["code"], "stale_source");
        } else {
            assert_eq!(stopped["status"], "cancelled");
        }
        if matches!(order, "session" | "file") {
            assert!(
                c.player.jobs.next().is_none(),
                "{order} retargeted the old question"
            );
            assert_eq!(record(&mail, 4, "done")["field"], "input");
            c.send(json!({"seq":5,"type":"reply","response":{"after":saved["position"]}}));
        }
        let (_, Work::Count(prompt)) = c.player.job() else {
            panic!()
        };
        assert_eq!(prompt.messages[0]["content"], "Keep this.");
    }
}

#[test]
fn stop_distinguishes_a_live_transcript_return_from_a_stale_one() {
    for (source, kind) in [
        ("live", "record"),
        ("expired", "record"),
        ("revoked", "record"),
        ("key_removed", "record"),
        ("clock_change", "record"),
        ("live", "reply"),
        ("expired", "reply"),
        ("revoked", "reply"),
        ("key_removed", "reply"),
        ("clock_change", "reply"),
    ] {
        let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
        c.send(json!({"seq":1,"type":"record","user_text":"Keep this."}));
        c.count();
        c.arm();
        c.hold(2, 30);
        assert_eq!(c.transcribe("Newer.")["state"]["source"], 2);
        if source == "expired" {
            c.game
                .binding
                .as_mut()
                .unwrap()
                .voice
                .source
                .as_mut()
                .unwrap()
                .1 -= SILENT;
        } else if source == "revoked" {
            c.state["paused"] = true.into();
        } else if source == "key_removed" {
            // Stop and the next tick can reach the host in one publication.
            c.state = json!({"paused":false,"input":2});
        } else if source == "clock_change" {
            let mut sample = c.sample.unwrap();
            sample.wall += Duration::from_secs(4);
            assert!(c.game.binding.as_mut().unwrap().voice.arm_at(sample));
        }
        let words = if kind == "record" {
            json!({"seq":3,"type":"record","source":2,"user_text":"Newer."})
        } else {
            json!({"seq":3,"type":"reply","source":2,"response":{"user_text":"Newer."}})
        };
        c.cut = 3;
        c.write(&[words, json!({"seq":4,"type":"reply","response":{}})]);
        let mail = c.step();
        let mail = finish_batch(&mut c, mail);
        let stopped = record(&mail, 3, "done");
        if kind == "record" {
            assert_eq!(stopped["code"], "stale_source");
        } else {
            assert_eq!(stopped["status"], "cancelled");
        }
        if source != "live" {
            let (_, Work::Count(prompt)) = c.player.job() else {
                panic!()
            };
            assert_eq!(prompt.messages[0]["content"], "Keep this.");
        } else {
            assert!(c.player.jobs.next().is_none());
            assert_eq!(record(&mail, 4, "done")["field"], "input");
        }
    }
}

#[test]
fn an_invalid_return_only_blocks_fallback_for_a_live_press() {
    for (source, cut) in [(2, 0), (2, 3), (1, 3), (1, 0)] {
        let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
        c.send(json!({"seq":1,"type":"record","user_text":"Keep this."}));
        c.count();
        c.arm();
        c.hold(2, 30);
        c.transcribe("Newer.");
        c.cut = cut;
        c.write(&[
            json!({"seq":3,"type":"record","source":source,"user_text":"Newer.","after":false}),
            json!({"seq":4,"type":"reply","response":{}}),
        ]);
        let mail = c.step();
        let mail = finish_batch(&mut c, mail);
        assert_eq!(record(&mail, 3, "done")["field"], "after");
        if source == 2 {
            assert!(
                c.player.jobs.next().is_none(),
                "answered older input, cut={cut}"
            );
            assert_eq!(record(&mail, 4, "done")["field"], "input");
        } else {
            let (_, Work::Count(prompt)) = c.player.job() else {
                panic!()
            };
            assert_eq!(prompt.messages[0]["content"], "Keep this.");
        }
    }
}

#[test]
fn a_queued_guard_keeps_its_original_position_and_an_oversized_result_retires_once() {
    let mut c = Client::open(json!({"llm":LLM}));
    let initial = c.step()["state"]["position"].clone();
    c.send(json!({"seq":1,"type":"reply","response":{"user_text":"Question"}}));
    c.count();
    let (job, Work::Generate(_)) = c.player.job() else {
        panic!()
    };
    let text = "🪴".repeat(11000);
    job.send(ResultPart::Text(text.clone()));
    let interim = c.step();
    let shown = interim["state"]["caption"]["text"].as_str().unwrap();
    assert!(text.starts_with(shown) && shown.chars().count() > 10000 && shown != text);
    job.send(ResultPart::Finished(Decoded::Stop));
    let mail = c.step();
    let result = record(&mail, 1, "done");
    assert_eq!(result["admitted"], true);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["code"], "result_too_large");
    assert!(mail["state"].get("caption").is_none());
    assert_eq!(result["position"], mail["state"]["position"]);
    assert!(result.get("calls").is_none());
    assert!(result.get("text").is_none());
    c.game.binding.as_mut().unwrap().next_beat = Instant::now();
    assert_eq!(c.step()["records"], mail["records"]);
    let old = c.send(json!({"seq":2,"type":"reply","response":{"after":initial,"say":"stale"}}));
    assert_eq!(record(&old, 2, "done")["code"], "stale_position");
}

#[test]
fn a_live_peer_cannot_keep_unconfirmed_delivery_forever_by_sending_heartbeats() {
    let mut c = Client::open(json!({"llm":LLM}));
    let start = Instant::now() - Duration::from_secs(11);
    c.game
        .binding
        .as_mut()
        .unwrap()
        .queue(1, refusal("invalid_request", "record"), start);
    c.write(&[]);
    assert_eq!(c.step()["state"]["status"], "reset");
    assert!(!c.game.linked());
}

#[test]
fn an_app_frame_can_fill_the_entire_ceiling_and_one_more_byte_is_rejected() {
    let folder = Folder::new();
    let path = folder.0.join("to_boubou.txt");
    let base = hello("L", GAME);
    let mut seen = String::new();
    for control in ["\t", "\x7f"] {
        fs::write(&path, base.replace(GAME, &format!("{GAME}{control}"))).unwrap();
        assert!(Frame::read(&path, &mut seen).is_none());
    }
    let padded = |n| format!("{}{}\n", base.trim_end(), " ".repeat(n - base.len()));
    fs::write(&path, padded(APP_BYTES + 1)).unwrap();
    assert!(Frame::read(&path, &mut seen).is_none());
    fs::write(&path, padded(APP_BYTES)).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), APP_BYTES as u64);
    assert!(Frame::read(&path, &mut seen).is_some());
}

#[test]
fn a_blocked_suffix_retains_its_number_and_progress_on_the_same_publication() {
    let mut c = Client::open(json!({"llm":LLM}));
    let batch: Vec<_> = (1..=1500)
        .map(|seq| json!({"type":"unknown","seq":seq}))
        .collect();
    c.write(&batch);
    let mut mail = c.step();
    assert!(mail["through"].as_u64().unwrap() < 1500);
    assert!(!mail["records"].as_array().unwrap().is_empty());
    let first = mail["records"].as_array().unwrap();
    let next = c.step();
    assert!(next["records"].as_array().unwrap().starts_with(first));
    assert!(next["through"].as_u64() >= mail["through"].as_u64());
    mail = next;
    let mut acknowledged = 0;
    while acknowledged < 1500 {
        let records = mail["records"].as_array().unwrap();
        assert!(!records.is_empty());
        for event in records {
            acknowledged += 1;
            assert_eq!(event["seq"], acknowledged);
            assert_eq!(event["request"], acknowledged);
        }
        c.through = acknowledged;
        let index = mail["through"].as_u64().unwrap() as usize;
        c.write(&batch[index..]);
        mail = c.step();
    }
    assert_eq!(mail["through"], 1500);
    assert_eq!(mail["records"], json!([]));
}

#[test]
fn an_expired_native_grant_and_a_slow_poll_keep_typed_work_usable() {
    let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
    c.arm();
    let grant = c.game.talk_until().unwrap().2;
    c.game.fence_expired_key(grant, Some(grant));
    assert!(c.game.take_key_reset());
    assert!(c.game.talk_until().is_none());
    c.game.binding.as_mut().unwrap().heard = Instant::now() - SILENT;
    c.state = json!({"paused":true,"input":2});
    let mail =
        c.send(json!({"seq":1,"type":"reply","response":{"user_text":"Read my inventory."}}));
    assert_eq!(mail["through"], 1);
    assert_eq!(mail["state"]["ready"], true);
    assert!(mail["state"].get("grant").is_none());
    assert!(c.game.talk_until().is_none());
    let (job, Work::Count(_)) = c.player.job() else {
        panic!()
    };
    c.send(json!({"seq":2,"type":"cancel","request":1}));
    assert!(job.cancelled());
    assert_eq!(record(&c.step(), 1, "done")["admitted"], false);
}

#[test]
fn a_large_background_backlog_yields_to_the_first_valid_player_request() {
    let mut c = Client::open(json!({"llm":LLM}));
    let mut private = json!({"conversation":"none","input":[{"type":"message","role":"user",
        "content":[{"type":"input_text","text":"Check."}]}]});
    let metadata = json!({"data":"x".repeat(APP_BYTES / 2)});
    private["metadata"] = metadata.clone();
    for seq in [1, 2] {
        let ack = c.send(json!({"seq":seq,"type":"reply","background":true,"response":private}));
        assert_eq!(ack["through"], seq);
    }
    let (count, Work::Count(_)) = c.player.job() else {
        panic!()
    };
    let mut question = json!({"user_text":"Where?","metadata":metadata,"voice":"bad"});
    c.send(json!({"seq":3,"type":"reply","response":question}));
    assert!(!count.cancelled());
    question.as_object_mut().unwrap().remove("voice");
    let next = c.send(json!({"seq":4,"type":"reply","response":question}));
    assert_eq!(next["through"], 4);
    assert!(count.cancelled());
    let (_, Work::Count(prompt)) = c.player.job() else {
        panic!()
    };
    assert_eq!(prompt.messages.last().unwrap()["content"], "Where?");
}

#[test]
fn cancelling_a_background_job_passes_a_blocked_prefix_without_touching_the_player() {
    let mut c = Client::open(json!({"llm":LLM,"tts":TTS}));
    let after = c.step()["state"]["position"].clone();
    c.send(json!({"seq":1,"type":"reply","response":{"after":after,"say":"Welcome."}}));
    let done = record(&c.synthesize("Welcome.", 24000), 1, "done");
    let response = json!({"conversation":"none","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"Check."}]}]});
    c.send(json!({"seq":2,"type":"reply","background":true,"response":response}));
    let (count, Work::Count(_)) = c.player.job() else {
        panic!()
    };
    c.player.full = true;
    let mut batch: Vec<_> = (3..=1500)
        .map(|seq| json!({"seq":seq,"type":"unknown"}))
        .collect();
    batch.push(json!({"seq":1501,"type":"cancel","request":2}));
    c.write(&batch);
    let mail = c.step();
    assert!(mail["through"].as_u64().unwrap() < 1501);
    assert!(count.cancelled());
    assert_eq!(c.player.cuts, 0);
    assert!(c.player.playing());
    assert_eq!(mail["state"]["position"], done["position"]);
}

#[test]
fn an_earlier_playback_cut_during_count_rejects_the_original_guard() {
    let mut c = Client::open(json!({"llm":LLM,"tts":TTS}));
    let after = c.step()["state"]["position"].clone();
    c.send(json!({"type":"reply","seq":1,"response":{"after":after,"say":"Start at the door."}}));
    let first = record(&c.synthesize("Start at the door.", 48000), 1, "done");
    let after = first["position"].clone();
    c.send(json!({"type":"reply","seq":2,"response":{"after":after,"output_modalities":["text"]}}));
    let (count, Work::Count(_)) = c.player.job() else {
        panic!()
    };
    let mut report = c.player.items.pop_front().unwrap();
    report.samples = 18000;
    report.status = DeliveryStatus::Failed;
    c.player.reports.push(report);
    let mail = c.step();
    assert!(count.cancelled());
    let correction = record(&mail, 1, "playback");
    assert_eq!(correction["text"], "Start");
    assert_ne!(correction["position"], after);
    assert_eq!(record(&mail, 1, "done"), first);
    assert_eq!(record(&mail, 2, "done")["code"], "stale_position");
    count.send(ResultPart::Count(Some(8)));
    c.step();
    assert!(c.player.jobs.next().is_none());
}

#[test]
fn a_queued_private_deadline_includes_time_before_dispatch() {
    let mut c = Client::open(json!({"llm":LLM}));
    let private = json!({"seq":2,"type":"reply","background":true,"timeout_ms":10,
        "response":{"conversation":"none","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"check"}]}]}});
    c.send(json!({"seq":1,"type":"reply","response":{"user_text":"Still talking."}}));
    let (current, Work::Count(_)) = c.player.job() else {
        panic!()
    };
    c.write(&[private]);
    c.game
        .receive(Instant::now() - Duration::from_millis(20))
        .unwrap();
    let mail = c.step();
    assert_eq!(record(&mail, 2, "done")["code"], "timeout");
    assert!(!current.cancelled());
    assert!(c.player.jobs.next().is_none());
}

#[test]
fn an_old_transcript_cannot_preempt_a_newer_press_waiting_for_native_evidence() {
    let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
    for seq in 1..=6 {
        c.send(json!({"type":"record","seq":seq,"user_text":"Earlier."}));
        c.count();
    }
    c.arm();
    c.hold(7, 30);
    let transcript = record(&c.transcribe("Earlier question."), 7, "transcript");
    c.write(&[
        c.report(8, 300, 420),
        json!({"seq":9,"type":"reply","source":7,"response":{"user_text":transcript["text"]}}),
    ]);
    let mail = c.step();
    assert_eq!(mail["cut"], 0);
    assert_eq!(record(&mail, 9, "done")["code"], "stale_source");
    assert_eq!(mail["state"]["foreground"], 7);
    assert!(c.player.jobs.next().is_none());
    let edge = c.sample.unwrap().before + Duration::from_millis(350);
    assert!(c.game.claim_talk_key(Some(edge), edge, None).is_some());
    assert!(c.game.accept_press(&mut c.player).unwrap());
    let mail = c.transcribe("New question.");
    assert_eq!(record(&mail, 8, "transcript")["text"], "New question.");
    assert_eq!(mail["state"]["foreground"], 8);
}

#[test]
fn a_refused_playback_correction_retires_only_its_own_report() {
    let mut c = Client::open(json!({"llm":LLM,"tts":TTS}));
    c.send(json!({"seq":1,"type":"reply","response":{"user_text":"Question."}}));
    let (count, Work::Count(_)) = c.player.job() else {
        panic!()
    };
    // A late device callback names a source no longer known to the session.
    c.game
        .binding
        .as_mut()
        .unwrap()
        .requests
        .audio
        .insert("gone".into(), 1);
    c.player.reports.push(Playback {
        item: "gone".into(),
        rate: 24000,
        samples: 20,
        status: DeliveryStatus::Failed,
    });
    let mail = c.step();
    assert!(c.game.binding.as_ref().unwrap().requests.reports.is_empty());
    let correction = record(&mail, 1, "playback");
    assert_eq!(correction["code"], "item_not_found");
    assert_eq!(correction["samples"], 20);
    assert!(correction.get("text").is_none());
    assert!(!count.cancelled());
    count.send(ResultPart::Count(Some(12)));
    assert!(record(&c.step(), 1, "input")["position"].is_string());
}

fn count_queued_record(c: &mut Client) -> Value {
    // The previous tick may have spent its poll budget delivering Recorded.
    // Give the session a turn to dispatch the next count.
    c.step();
    c.count()
}

#[test]
fn a_full_session_keeps_the_suffix_and_a_targeted_cancel_still_passes() {
    let mut c = Client::open(json!({"llm":LLM}));
    let mut batch = vec![json!({"type":"reply","seq":1,"response":{"user_text":"Pending."}})];
    batch.extend((2..=90).map(|seq| json!({"type":"record","seq":seq,"user_text":"Fact."})));
    c.write(&batch);
    let mut mail = c.step();
    let (count, Work::Count(_)) = c.player.job() else {
        panic!()
    };
    while c.player.session.can_queue(1) && !c.game.binding.as_ref().unwrap().pending.is_empty() {
        mail = c.step();
    }
    assert_eq!(mail["records"], json!([]));
    assert!(!c.game.binding.as_ref().unwrap().pending.is_empty());
    batch.push(json!({"type":"cancel","seq":91,"request":1}));
    c.write(&batch);
    c.step();
    assert!(count.cancelled());
    for _ in 2..=90 {
        mail = count_queued_record(&mut c);
    }
    assert_eq!(mail["through"], 91);
    assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
    assert_eq!(record(&mail, 91, "done")["status"], "completed");
    for seq in 2..=90 {
        assert!(record(&mail, seq, "recorded")["position"].is_string());
    }
}

#[test]
fn a_full_speaker_does_not_hold_an_unrelated_text_terminal() {
    let mut c = Client::open(json!({"llm":LLM,"tts":TTS}));
    c.send(json!({"seq":1,"type":"reply","response":{"user_text":"Question.","output_modalities":["text"]}}));
    c.count();
    let (job, Work::Generate(_)) = c.player.job() else {
        panic!()
    };
    c.player.full = true;
    job.send(ResultPart::Text("Only words.".into()));
    job.send(ResultPart::Finished(Decoded::Stop));
    assert_eq!(record(&c.step(), 1, "done")["text"], "Only words.");
    assert_eq!(c.player.cuts, 0);
}

#[test]
fn cancelling_one_hold_does_not_cancel_the_next_report_on_its_grant() {
    let mut c = Client::open(json!({"stt":STT}));
    c.arm();
    c.hold(1, 20);
    c.write(&[c.report(2, 300, 420)]);
    c.step();
    let mail = c.send(json!({"type":"cancel","seq":3,"request":1}));
    assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
    assert_eq!(record(&mail, 3, "done")["status"], "completed");
    assert!(c.game.take_key_reset());
    assert_eq!(mail["state"]["grant"], c.state["grant"]);
    let edge = c.sample.unwrap().before + Duration::from_millis(350);
    assert!(c.game.claim_talk_key(Some(edge), edge, None).is_some());
    assert!(c.game.accept_press(&mut c.player).unwrap());
    assert_eq!(
        record(&c.transcribe("New."), 2, "transcript")["text"],
        "New."
    );
}

#[test]
fn the_bytes_of_a_waiting_count_prevent_handoff_of_a_second_large_record() {
    let mut c = Client::open(json!({"llm":LLM}));
    // Escaped frames exceed the shared queue together while both UTF-8
    // messages fit the independent worker prompt budget.
    let words = "🦉".repeat(APP_BYTES / 24 + 1);
    for seq in 1..=2 {
        let mail = c.send(json!({"seq":seq,"type":"record","user_text":words}));
        assert_eq!(mail["records"], json!([]));
    }
    assert_eq!(
        c.game
            .binding
            .as_ref()
            .unwrap()
            .pending
            .front()
            .unwrap()
            .seq,
        2
    );
    assert!(record(&c.count(), 1, "recorded")["position"].is_string());
    c.step();
    assert!(record(&c.count(), 2, "recorded")["position"].is_string());
}

#[test]
fn a_deferred_audio_chunk_cannot_block_an_unrelated_cancellation() {
    let mut c = Client::open(json!({"llm":LLM,"tts":TTS}));
    let after = c.step()["state"]["position"].clone();
    c.send(json!({"seq":1,"type":"reply","response":{"after":after,"say":"First."}}));
    let (speech, Work::Speak(..)) = c.player.job() else {
        panic!()
    };
    speech.send(ResultPart::Pcm(vec![1; 1920]));
    c.step();
    c.player.full = true;
    speech.send(ResultPart::Pcm(vec![1; 1920]));
    c.step();
    let private = json!({"conversation":"none","input":[{"type":"message","role":"user",
        "content":[{"type":"input_text","text":"Check."}]}]});
    c.send(json!({"seq":2,"type":"reply","response":private}));
    let mail = c.send(json!({"seq":3,"type":"cancel","request":2}));
    assert_eq!(record(&mail, 2, "done")["status"], "cancelled");
    assert_eq!(record(&mail, 3, "done")["status"], "completed");
    assert_eq!(c.player.items[0].samples, 1920);
    assert_eq!(c.player.cuts, 0);
    assert!(!speech.cancelled());
}

#[test]
fn revoking_input_discards_both_waiting_and_claimed_presses_without_cutting_speech() {
    for change in ["key", "grant", "generation", "clock", "voice", "lapse"] {
        for claimed in [false, true] {
            let mut c = Client::open(json!({"stt":STT,"tts":TTS}));
            c.arm();
            let after = c.player.session.position();
            c.send(
                json!({"seq":1,"type":"reply","response":{"after":after,"say":"Still playing."}}),
            );
            c.synthesize("Still playing.", 24_000);
            let grant = c.state["grant"].clone();
            c.send(c.report(2, 30, 120));
            let edge = c.sample.unwrap().before + Duration::from_millis(60);
            if claimed {
                assert!(c.game.claim_talk_key(Some(edge), edge, None).is_some());
            }
            match change {
                "key" => c.state["key"] = json!({"mouse":2}),
                "generation" => c.state["input"] = 3.into(),
                "grant" => c.state["grant"] = "withdrawn".into(),
                "voice" => c.game.offer_desktop_voice(|_| false),
                "clock" => {
                    let mut bad = c.sample.unwrap();
                    bad.wall -= Duration::from_secs(2);
                    assert!(c.game.binding.as_mut().unwrap().voice.arm_at(bad));
                }
                "lapse" => c.game.binding.as_mut().unwrap().heard = Instant::now() - STALE,
                _ => unreachable!(),
            }
            c.write(&[]);
            let mail = c.step();
            assert_eq!(record(&mail, 2, "done")["status"], "cancelled");
            assert_ne!(mail["state"]["grant"], grant);
            assert!(c.game.take_key_reset());
            assert!(!c.game.take_key_reset());
            assert!(!c.game.accept_press(&mut c.player).unwrap());
            c.game.offer_desktop_voice(|_| true);
            c.arm();
            assert!(c.game.claim_talk_key(Some(edge), edge, None).is_none());
            assert!(!c.game.accept_press(&mut c.player).unwrap());
            assert!(c.player.playing());
            assert_eq!(c.player.cuts, 0);
        }
    }
}

#[test]
fn a_late_microphone_open_cannot_revive_a_revoked_hold() {
    let mut c = Client::open(json!({"stt":STT}));
    c.arm();
    c.hold(1, 30);
    c.game.show_mic(Some(true));
    assert_eq!(
        c.step()["state"]["mic"],
        json!({"request":1,"status":"ready"})
    );
    c.game.offer_desktop_voice(|_| false);
    c.game.show_mic(Some(true));
    c.game.commit(c.player.session(), vec![1; 8000]).unwrap();
    let mail = c.step();
    assert!(mail["state"].get("mic").is_none());
    assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
    assert!(c.player.jobs.next().is_none());
    c.game.offer_desktop_voice(|_| true);
    c.arm();
    c.hold(2, 300);
    assert_eq!(record(&c.transcribe("new"), 2, "transcript")["text"], "new");
}

#[test]
fn an_unmatched_press_and_an_unused_transcript_expire_without_speaking() {
    let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
    c.arm();
    c.send(c.report(1, 20, 90));
    let past = Instant::now() + desktop::key::LIFETIME + Duration::from_millis(1);
    c.game.binding.as_mut().unwrap().refresh_key(past).unwrap();
    assert_eq!(record(&c.step(), 1, "done")["code"], "unmatched_press");
    let edge = c.sample.unwrap().before + Duration::from_millis(60);
    assert!(c.game.claim_talk_key(Some(edge), edge, None).is_none());
    c.hold(2, 300);
    assert_eq!(c.transcribe("Question.")["state"]["source"], 2);
    c.game
        .binding
        .as_mut()
        .unwrap()
        .voice
        .source
        .as_mut()
        .unwrap()
        .1 -= SILENT;
    assert!(c.step()["state"].get("source").is_none());
    let late =
        c.send(json!({"seq":3,"type":"reply","source":2,"response":{"user_text":"Question."}}));
    assert_eq!(record(&late, 3, "done")["code"], "stale_source");
    assert!(c.player.jobs.next().is_none());
}

#[test]
fn a_full_background_queue_still_receives_a_press_and_yields_on_a_match() {
    let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
    c.arm();
    let n = (HOST_BYTES / protocol::failure_bytes()) as u64;
    let background = |seq| {
        json!({"seq":seq,"type":"reply","background":true,
        "response":{"conversation":"none","input":[{"type":"message","role":"user",
        "content":[{"type":"input_text","text":"Check."}]}]}})
    };
    c.write(&(1..=n).map(background).collect::<Vec<_>>());
    let mail = c.step();
    finish_batch(&mut c, mail);
    let (count, Work::Count(_)) = c.player.job() else {
        panic!()
    };
    c.write(&[
        background(n + 1),
        background(n + 2),
        c.report(n + 3, 30, 120),
    ]);
    let mail = c.step();
    assert_eq!(mail["through"], n + 3);
    let mail = finish_batch(&mut c, mail);
    assert_eq!(record(&mail, n + 2, "done")["code"], "busy");
    assert!(!count.cancelled());
    let edge = c.sample.unwrap().before + Duration::from_millis(60);
    assert!(c.game.claim_talk_key(Some(edge), edge, None).is_some());
    assert!(c.game.accept_press(&mut c.player).unwrap());
    assert!(count.cancelled());
}

#[test]
fn a_released_clip_waits_for_record_capacity_and_can_still_be_cancelled() {
    for (n, cancel, revoke) in [
        (65, false, false),
        (1, false, false),
        (65, true, false),
        (65, false, true),
    ] {
        let mut c = Client::open(json!({"stt":STT,"llm":LLM}));
        c.arm();
        c.hold(1, 30);
        // One count and 64 waiting records fill the slots. One large
        // escaped record leaves less than twenty seconds of PCM capacity.
        let text = if n == 1 {
            "🦉".repeat((7 << 19) / 12)
        } else {
            "x".into()
        };
        let records: Vec<_> = (2..=n + 1)
            .map(|seq| json!({"seq":seq,"type":"record","user_text":text}))
            .collect();
        c.write(&records);
        let mail = c.step();
        finish_batch(&mut c, mail);
        // Keep the simulated game live while the large record is counted.
        c.write(&[]);
        let samples = 320_000;
        assert!(!c.player.session.can_queue(samples * 2));
        c.game.capture_limit();
        c.game
            .commit(c.player.session(), vec![10; samples])
            .unwrap();
        c.game.unspoken();
        let mail = c.step();
        assert_eq!(mail["records"].as_array().unwrap().len(), 1);
        assert_eq!(mail["records"][0]["type"], "capture_limit");
        assert_eq!(mail["records"][0]["request"], 1);
        if revoke {
            c.game.revoke_key();
            assert_eq!(record(&c.step(), 1, "done")["status"], "cancelled");
        } else if cancel {
            let mail = c.send(json!({"seq":n+2,"type":"cancel","request":1}));
            assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
        }
        for _ in 0..n {
            count_queued_record(&mut c);
        }
        c.step();
        if !cancel && !revoke {
            let (job, Work::Recognize(pcm, _)) = c.player.job() else {
                panic!()
            };
            assert_eq!(pcm.len(), samples);
            job.send(ResultPart::Transcript("heard".into(), None));
            assert_eq!(record(&c.step(), 1, "transcript")["text"], "heard");
        }
        assert!(c.player.jobs.next().is_none());
    }
}

#[test]
fn large_idle_lines_leave_room_for_the_next_question_and_playback_corrections() {
    for large_text in [false, true] {
        let mut c = Client::open(json!({"llm":LLM,"tts":TTS}));
        let after = c.step()["state"]["position"].clone();
        let line = "Listen. ".repeat(256);
        c.send(json!({"seq":1,"type":"reply","response":{"after":after,"say":line}}));
        c.synthesize(&line, 24000);
        c.player.heard = 24000;
        let mut response =
            json!({"say":"Later.","conversation":"none","output_modalities":["text"]});
        if large_text {
            response["say"] = "a".repeat(APP_BYTES - 1024).into();
        } else {
            response["metadata"] = json!({"data":"x".repeat(APP_BYTES / 2)});
        }
        c.send(json!({"seq":2,"type":"reply","background":true,"response":response}));
        let mail = c.send(json!({"seq":3,"type":"reply","response":{"user_text":"Now?"}}));
        let playback = record(&mail, 1, "playback");
        assert_eq!(playback["status"], "interrupted");
        assert_eq!(playback["samples"], 24000);
        let done = record(&mail, 2, "done");
        if large_text {
            assert_eq!(done["code"], "result_too_large");
        } else {
            assert_eq!(done["text"], "Later.");
        }
        let (_, Work::Count(prompt)) = c.player.job() else {
            panic!()
        };
        assert_eq!(prompt.messages.last().unwrap()["content"], "Now?");
    }
}

#[test]
fn a_playback_receipt_can_fill_the_outbox_before_a_large_line_and_stop() {
    for with_background in [false, true] {
        let mut models = json!({"tts":TTS});
        if with_background {
            models["llm"] = LLM.into();
        }
        let mut c = Client::open(models);
        let mut after = c.step()["state"]["position"].clone();
        let line = "Listen. ".repeat(256);
        for seq in [1, 2] {
            c.send(json!({"seq":seq,"type":"reply","response":{"after":after,"say":line}}));
            let mail = c.synthesize(&line, 24000);
            after = record(&mail, seq, "done")["position"].clone();
        }
        // Leave too little room for the first playback receipt.
        c.send(
            json!({"seq":3,"type":"reply","response":{"conversation":"none",
            "output_modalities":["text"],"say":"x".repeat(HOST_BYTES - 6 * 1024)}}),
        );
        let mut response = json!({"output_modalities":["text"],"say":"x".repeat(APP_BYTES - 1024)});
        let seq = if with_background {
            c.send(json!({"seq":4,"type":"reply","background":true,"response":{
                "conversation":"none","output_modalities":["text"],
                "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"Idle"}]}]
            }}));
            c.count();
            let (job, Work::Generate(_)) = c.player.job() else {
                panic!()
            };
            job.send(ResultPart::Text(line.clone()));
            c.step();
            response["conversation"] = "none".into();
            5
        } else {
            c.player.reports.push(c.player.items.pop_front().unwrap());
            response["after"] = after;
            4
        };
        c.player.heard = 24000;
        let last = json!({"seq":seq,"type":"reply","response":response});
        c.write(std::slice::from_ref(&last));
        let mail = c.step();
        c.cut = seq;
        c.write(std::slice::from_ref(&last));
        c.step();
        assert!(c.player.items.is_empty());
        c.through = record(&mail, 3, "done")["seq"].as_u64().unwrap();
        let mail = c.send(last);
        assert_eq!(record(&mail, 1, "playback")["samples"], 24000);
        assert_eq!(record(&mail, 2, "playback")["status"], "interrupted");
        if with_background {
            assert_eq!(record(&mail, 4, "done")["status"], "cancelled");
            assert_eq!(record(&mail, seq, "done")["code"], "result_too_large");
        } else {
            // The first playback receipt filled the outbox before admission.
            assert_eq!(record(&mail, seq, "done")["status"], "cancelled");
        }
    }
}

#[test]
fn preempting_a_large_private_reply_keeps_the_next_question() {
    let mut c = Client::open(json!({"llm":LLM}));
    let bad = c.send(json!({"seq":1,"type":"reply","response":{"user_text":"Bad","metadata":1}}));
    assert_eq!(record(&bad, 1, "done")["field"], "metadata");
    c.send(json!({"seq":2,"type":"reply","background":true,"response":{
        "conversation":"none","metadata":{"data":"x".repeat(APP_BYTES - 1024)},
        "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"Idle"}]}]
    }}));
    c.count();
    let (job, Work::Generate(_)) = c.player.job() else {
        panic!()
    };
    job.send(ResultPart::Text("x".repeat(2048)));
    c.step();
    let mail = c.send(json!({"seq":3,"type":"reply","response":{"user_text":"Play"}}));
    assert_eq!(record(&mail, 2, "done")["status"], "cancelled");
    let (_, Work::Count(prompt)) = c.player.job() else {
        panic!()
    };
    assert_eq!(prompt.messages[0]["content"], "Play");
}

#[test]
fn yielding_mid_batch_does_not_start_idle_work_ahead_of_the_player() {
    let mut c = Client::open(json!({"llm":LLM}));
    c.player.full = true;
    c.write(&[
        json!({"seq":1,"type":"reply","background":true,"response":{"conversation":"none",
            "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"Idle"}]}]}}),
        json!({"seq":2,"type":"reply","response":{"user_text":"Play"}}),
    ]);
    c.step();
    assert!(c.player.jobs.next().is_none());
    c.player.full = false;
    c.step();
    let (_, Work::Count(prompt)) = c.player.job() else {
        panic!()
    };
    assert_eq!(prompt.messages[0]["content"], "Play");
}
