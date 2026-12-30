//! Match an edge of the app's selected button to one game report. Never accept a key
//! already down when focus, device, game epoch or microphone permission changes.
use crate::link::{
    Game, Host,
    app::{App, Button},
};
use anyhow::Result;
use boubou_runtime::audio::{MAX_TURN_SAMPLES, MIN_TURN_SAMPLES};
use serde::Deserialize;
use std::{
    ffi::{CString, c_char, c_void},
    ptr::{self, NonNull},
    slice,
    sync::LazyLock,
    time::Instant,
};

unsafe extern "C" {
    fn bou_input_available(
        bundle: *const c_char,
        program: *const c_char,
        pin: *const c_char,
    ) -> bool;
    fn bou_button(
        bundle: *const c_char,
        program: *const c_char,
        pin: *const c_char,
        key: i32,
        down: *mut bool,
        instant: *mut u64,
    ) -> u64;
    fn bou_mic_new(limit: usize, owner: u64, pressed: u64) -> *mut c_void;
    fn bou_mic_authorized() -> bool;
    fn bou_mic_poll(mic: *mut c_void, instant: u64) -> i32;
    fn bou_mic_peek(mic: *mut c_void, needed: usize) -> *const i16;
    fn bou_mic_end(mic: *mut c_void, output: *mut i16) -> usize;
}

#[derive(Deserialize)]
struct Program {
    id: String,
    mac_bundle: Option<String>,
    mac_program: Option<String>,
    mac_cdhash_base64: Option<String>,
}

static PROGRAMS: LazyLock<Vec<Program>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct Folder {
        #[serde(default)]
        apps: Vec<Program>,
    }
    let folders: Vec<Folder> =
        serde_json::from_str(include_str!("../link/mailboxes.json")).expect("shipped game folders");
    folders.into_iter().flat_map(|folder| folder.apps).collect()
});

// A shared app requires a matching signed bundle's opt-in. A redirected folder
// does not bind an app, even when the redirect points at a regular mailbox.
fn identity<T>(
    app: App<'_>,
    check: impl FnOnce(*const c_char, *const c_char, *const c_char) -> T,
) -> Option<T> {
    let (bundle, program, pin) = match app {
        App::Shared(id) => {
            crate::link::app::shared_input(id)?;
            (id, None, None)
        }
        App::Named(id) => {
            let app = PROGRAMS.iter().find(|app| app.id == id)?;
            let executable = CString::new(app.mac_program.as_deref()?).ok()?;
            let pin = app
                .mac_cdhash_base64
                .as_deref()
                .map(CString::new)
                .transpose()
                .ok()?;
            (app.mac_bundle.as_deref()?, Some(executable), pin)
        }
    };
    let bundle = CString::new(bundle).ok()?;
    Some(check(
        bundle.as_ptr(),
        program.as_ref().map_or(ptr::null(), |p| p.as_ptr()),
        pin.as_ref().map_or(ptr::null(), |p| p.as_ptr()),
    ))
}

// Link uses physical PC scan codes. Quartz uses the virtual codes in HIToolbox/Events.h.
// Negative values distinguish mouse buttons. Unsupported keys never alias another key.
fn quartz(button: Button) -> Option<i32> {
    let code = match button {
        Button::Mouse(n) => return (1..=5).contains(&n).then_some(-i32::from(n)),
        Button::Key(n) => n,
    };
    const X: i32 = -1;
    #[rustfmt::skip]
    const KEYS: [i32; 89] = [
         X, 53, 18, 19, 20, 21, 23, 22, 26, 28, 25, 29, 27, 24, 51, 48, // Esc to Tab
        12, 13, 14, 15, 17, 16, 32, 34, 31, 35, 33, 30, 36, 59,  0,  1, // Q to S
         2,  3,  5,  4, 38, 40, 37, 41, 39, 50, 56, 42,  6,  7,  8,  9, // D to V
        11, 45, 46, 43, 47, 44, 60, 67, 58, 49, 57,122,120, 99,118, 96, // B to F5
        97, 98,100,101,109, 71,  X, 89, 91, 92, 78, 86, 87, 88, 69, 83, // F6 to keypad 1
        84, 85, 82, 65,  X,  X, 10,103,111,
    ];
    let key = match code {
        0..=88 => KEYS[usize::from(code)],
        0x64..=0x6b => [105, 107, 113, 106, 64, 79, 80, 90][usize::from(code - 0x64)],
        0x9c => 76, // keypad Enter
        0x9d => 62, // right Control
        0xb5 => 75, // keypad divide
        0xb8 => 61, // right Option
        0xc7..=0xd3 => {
            [115, 126, 116, X, 123, X, 124, X, 119, 125, 121, 114, 117][usize::from(code - 0xc7)]
        }
        0xdb..=0xdd => [55, 54, 110][usize::from(code - 0xdb)],
        _ => X,
    };
    (key != X).then_some(key)
}

#[test]
fn talk_buttons_do_not_alias_other_keys() {
    let mut keys = std::collections::HashSet::new();
    for code in 0..=u8::MAX {
        for button in [Button::Key(code), Button::Mouse(code)] {
            if let Some(key) = quartz(button) {
                assert!(keys.insert(key), "ambiguous key {button:?}");
            }
        }
    }
    assert_eq!(quartz(Button::Key(157)), Some(62)); // right Control
    assert_eq!(quartz(Button::Key(100)), Some(105)); // F13
    assert_eq!(quartz(Button::Mouse(4)), Some(-4));
    assert_eq!(quartz(Button::Mouse(0)), None);
    assert_eq!(quartz(Button::Key(0)), None);
}

struct Microphone(NonNull<c_void>);

impl Microphone {
    /// The first `needed` samples of a hold just confirmed by `bou_mic_poll`.
    fn preview(&self, needed: usize) -> Option<&[i16]> {
        // SAFETY: a non-null result has `needed` published samples. The callback only
        // appends after them, and the buffer lives until this handle is consumed.
        unsafe {
            let pcm = bou_mic_peek(self.0.as_ptr(), needed);
            (!pcm.is_null()).then(|| slice::from_raw_parts(pcm, needed))
        }
    }

    fn release(self) -> Vec<i16> {
        let mut pcm = vec![0; MAX_TURN_SAMPLES];
        // SAFETY: the retained handle is consumed exactly once. The queue was opened
        // with MAX_TURN_SAMPLES and stops before copying into this caller's buffer.
        let count = unsafe { bou_mic_end(self.0.as_ptr(), pcm.as_mut_ptr()) };
        std::mem::forget(self);
        pcm.truncate(count);
        pcm
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        // SAFETY: a null output disposes the owned handle without returning audio.
        unsafe { bou_mic_end(self.0.as_ptr(), ptr::null_mut()) };
    }
}

#[derive(Default)]
pub(crate) struct Input {
    grant: Option<(u64, Button, Instant)>,
    previous: Option<Instant>,
    up: Option<Instant>,
    down: Option<(Instant, u64)>,
    through: Option<Instant>,
    mic: Option<Microphone>,
}

impl Input {
    pub(crate) fn available(app: App<'_>) -> bool {
        identity(app, |id, program, pin| {
            // SAFETY: the strings are borrowed for the synchronous check only.
            unsafe { bou_input_available(id, program, pin) }
        }) == Some(true)
    }

    fn held(&self) -> bool {
        self.mic.is_some()
    }

    fn discard(&mut self, game: &mut Game) {
        if self.held() {
            game.show_mic(None);
            game.unspoken();
        }
        // A refused press can leave the previous transcript eligible.
        // Keep its owner until the grant itself ends.
        *self = Self {
            grant: self.grant.filter(|_| game.takes_speech()),
            ..Self::default()
        };
    }

    fn finish(&mut self, game: &mut Game, limited: bool) -> Option<Vec<i16>> {
        let mic = self.mic.take()?;
        game.show_mic(None);
        Self::captured(game, mic.release(), limited)
    }

    fn captured(game: &mut Game, pcm: Vec<i16>, limited: bool) -> Option<Vec<i16>> {
        // Zero also signals a failed close. A valid short clip still reached the limit.
        if limited && !pcm.is_empty() {
            game.capture_limit();
        }
        if pcm.len() < MIN_TURN_SAMPLES {
            game.unspoken();
            return None;
        }
        Some(pcm)
    }

    pub(crate) fn poll(
        &mut self,
        game: &mut Game,
        host: &mut impl Host,
    ) -> Result<Option<Vec<i16>>> {
        let now = Instant::now();
        if let Some((_, _, until)) = self.grant {
            game.fence_expired_key(now, Some(until));
        }
        let mut down = false;
        let mut instant = 0;
        let observed = game.talk_until().and_then(|(app, button, until)| {
            let key = quartz(button)?;
            let owner = identity(app, |id, program, pin| {
                // SAFETY: synchronous check with borrowed strings and writable output fields.
                unsafe { bou_button(id, program, pin, key, &mut down, &mut instant) }
            })?;
            (owner != 0 && Instant::now() < until).then_some((owner, button, down, instant))
        });
        self.tick(game, host, observed, now)
    }

    fn tick(
        &mut self,
        game: &mut Game,
        host: &mut impl Host,
        observed: Option<(u64, Button, bool, u64)>,
        now: Instant,
    ) -> Result<Option<Vec<i16>>> {
        let sampled = Instant::now();
        // Revoke before a waiting clip or a returned transcript can enter Session.
        // Only act on the sample after reading pause, key changes and Stop.
        if let Some((app, key, _)) = self.grant
            && observed.is_none_or(|(owner, button, ..)| app != owner || key != button)
        {
            game.revoke_key();
        }
        game.tick_with(host, self.held())?;
        game.check_desktop_key_clock();
        let reset = game.take_key_reset();
        let (Some((owner, button, down, instant)), Some((_, _, until))) =
            (observed, game.talk_until())
        else {
            self.discard(game);
            return Ok(None);
        };
        if !game.direct_input() {
            game.revoke_key();
        }
        if reset || !game.takes_speech() {
            self.discard(game);
            return Ok(None);
        }
        self.grant = Some((owner, button, until));
        if !down {
            self.up = Some(now);
            self.through = None;
            if let Some((press, _)) = self.down.take() {
                self.previous = Some(press);
            }
            return Ok(self.finish(game, false));
        }
        let Some(up) = self.up else { return Ok(None) };
        let (press, started) = *self.down.get_or_insert((sampled, instant));
        if let Some(mic) = &self.mic {
            // SAFETY: the handle lives through this call on the sole polling thread.
            let state = unsafe { bou_mic_poll(mic.0.as_ptr(), instant) };
            if state < 0 {
                game.revoke_key();
                self.discard(game);
            } else if state == 2 {
                // Finish once. Only an observed key-up can arm a new press.
                self.up = None;
                self.through = None;
                return Ok(self.finish(game, true));
            } else {
                game.show_mic(Some(state > 0));
                if state > 0
                    && let Some(needed) = host.session().preview_samples()
                    && let Some(pcm) = mic.preview(needed)
                {
                    game.preview(host.session(), pcm);
                }
            }
        } else {
            if self.through.is_none() {
                self.through = game.claim_talk_key(Some(up), press, self.previous);
            }
            if self.through.is_some_and(|end| now >= end) {
                // SAFETY: checks OS permission without opening a device. A
                // permission prompt consumes this press, leaving speech alone.
                if !unsafe { bou_mic_authorized() } {
                    game.revoke_key();
                    self.discard(game);
                    return Ok(None);
                }
                if !game.accept_press(host)? {
                    self.discard(game);
                    return Ok(None);
                }
                game.mic_opening();
                // SAFETY: returns either a newly retained queue or null, including on denial.
                let handle = unsafe { bou_mic_new(MAX_TURN_SAMPLES, owner, started) };
                let Some(mic) = NonNull::new(handle) else {
                    game.revoke_key();
                    self.discard(game);
                    return Ok(None);
                };
                self.mic = Some(Microphone(mic));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
impl Input {
    pub(crate) fn limited(game: &mut Game, samples: usize) -> Option<Vec<i16>> {
        Self::captured(game, vec![1; samples], true)
    }

    pub(crate) fn observe_release(
        &mut self,
        game: &mut Game,
        host: &mut impl Host,
        owner: Option<u64>,
    ) {
        let observed = owner.map(|owner| (owner, game.talk_until().unwrap().1, false, 0));
        self.tick(game, host, observed, Instant::now()).unwrap();
    }
}
