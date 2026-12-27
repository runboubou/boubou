//! Shared files in loader order, followed by the chosen voice file, if any.
//! The first speaker of each binding is its default.
use super::{Asset, POCKET_SPEECH_PROFILE, Speech, Synth, native::onnx};

macro_rules! readers {
    ($($key:ident: ($model:expr,$backend:literal,$reader:expr,$languages:expr,$peak:literal)
      [$($file:expr),*] {
          $first:literal => $state:expr $(, $id:literal => $style:expr $(; $lang:expr)? )*
      })*) => {
        $(pub(crate) const $key: Speech = Speech {
            model:$model,backend:$backend,reader:$reader,voice:$first,
            languages:$languages,files:&[$($file),*],state:$state,peak:$peak << 30,
        };)*
        pub(super) const SPEECH:&[Speech]=&[$($key),*];
        pub(super) const VOICES:&[Speech]=&[$($(Speech {
            voice:$id, state:$style, $(languages:$lang,)? ..$key
        },)*)*];
    };
}

macro_rules! snapshot {
    ($name:ident, $repo:literal, $rev:literal) => {
        macro_rules! $name {
            ($file:literal, $size:literal, $digest:literal) => {
                Asset {
                    path: concat!("hub/", $repo, "/snapshots/", $rev, "/", $file),
                    size: $size,
                    sha256: $digest,
                }
            };
        }
    };
}

snapshot!(
    tokenizer,
    "models--kyutai--pocket-tts-without-voice-cloning",
    "00eac05ed3d16bdc3f6b5d598874019c34a89214"
);
snapshot!(
    pocket,
    "models--kyutai--pocket-tts-without-voice-cloning",
    "a7056f505a4a8ca72d8b5fb1440071d6f1a35739"
);
snapshot!(
    phonon,
    "models--gradium--phonon-31m-en",
    "8c64b55ec301728e2d1695bfea87a08a267d0c2d"
);
snapshot!(
    speaker,
    "models--gradium--phonon-voices",
    "da6c9ec0d47be8df5c87c730a3aa97187f3229c3"
);
snapshot!(
    mms,
    "models--Xenova--mms-tts-eng",
    "3f8955a2adbd6487ce57420620d4916de22b9dac"
);
snapshot!(
    supertonic,
    "models--Supertone--supertonic-3",
    "724fb5abbf5502583fb520898d45929e62f02c0b"
);
snapshot!(
    kokoro,
    "models--onnx-community--Kokoro-82M-v1.0-ONNX",
    "1939ad2a8e416c0acfeecc08a694d14ef25f2231"
);
snapshot!(
    mini_0_8,
    "models--KittenML--kitten-tts-mini-0.8",
    "c02725660cea441db4c383af69f1f26f5cd00947"
);
snapshot!(
    english,
    "models--Serkan007--espeak-ng-data",
    "6180e37b3c7b7aa3b6fbf99a284cd081139b2459"
);
snapshot!(
    micro_0_8,
    "models--KittenML--kitten-tts-micro-0.8",
    "1ccf72b2c2048fd17efac7de2fab32d10e225084"
);
snapshot!(
    nano_0_8_fp32,
    "models--KittenML--kitten-tts-nano-0.8-fp32",
    "e73cfb095bd949c786ccdcf3b8ab04eb36c47442"
);
snapshot!(
    nano_0_8_int8,
    "models--KittenML--kitten-tts-nano-0.8-int8",
    "84781d74e29ee25217551556398b42f80593a813"
);
snapshot!(
    mini_0_1,
    "models--KittenML--kitten-tts-mini-0.1",
    "01d5d9ef9d365444e6d3669f7f3fe8a20bad9439"
);
snapshot!(
    nano_0_1,
    "models--KittenML--kitten-tts-nano-0.1",
    "7d99aae46867223af52d5ea16d076d8839ce1a2e"
);
snapshot!(
    nano_0_2,
    "models--KittenML--kitten-tts-nano-0.2",
    "9c81564aa56c6fb79f83780e87099357b88d6617"
);
snapshot!(
    livebabel_chattts_onnx,
    "models--XHxiehuan--LiveBabel-ChatTTS-ONNX",
    "f5172704b11e0861b02833904720fd01d259ee3e"
);
snapshot!(
    chattts,
    "models--2Noise--ChatTTS",
    "1a3c04a8b0651689bd9242fbb55b1f4b5a9aef84"
);
snapshot!(
    qwen3_tts_12hz_0_6b_customvoice,
    "models--Qwen--Qwen3-TTS-12Hz-0.6B-CustomVoice",
    "85e237c12c027371202489a0ec509ded67b5e4b5"
);
snapshot!(
    qwen3_tts_12hz_1_7b_customvoice,
    "models--Qwen--Qwen3-TTS-12Hz-1.7B-CustomVoice",
    "0c0e3051f131929182e2c023b9537f8b1c68adfe"
);
snapshot!(
    omnivoice,
    "models--k2-fsa--OmniVoice",
    "c5fdb5ccb189668d56333f77ba2629f4cd7535f4"
);
snapshot!(
    qwen3_tts_12hz_0_6b_base,
    "models--Qwen--Qwen3-TTS-12Hz-0.6B-Base",
    "5d83992436eae1d760afd27aff78a71d676296fc"
);
snapshot!(
    qwen3_tts_12hz_1_7b_base,
    "models--Qwen--Qwen3-TTS-12Hz-1.7B-Base",
    "fd4b254389122332181a7c3db7f27e918eec64e3"
);
snapshot!(
    voxcpm2,
    "models--openbmb--VoxCPM2",
    "7936080b41163874f38610f46f438e2c0757f9fd"
);

readers! {
    POCKET: (POCKET_SPEECH_PROFILE, "xn", Synth::Pocket("base"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_2026-10/model.safetensors", 219029196, "4c56cbd171c63e8a26ea61f5d48b8a0cd8f3c51f4652c0ab9a19bfcced8c931d")
    ] {
        "alba" => Some(pocket!("languages/english_2026-10/embeddings/alba.safetensors", 6244152, "5850f417028fb2bf6de31e5e395e56ee7a21ac0e52ef31aebd4a6a2847d72e9c")),
        "marius" => Some(pocket!("languages/english_2026-10/embeddings/marius.safetensors", 6244152, "05621a1fa88bfe110063dd6fd206d0262891e374a36a04edc309317e961f14c9")),
        "javert" => Some(pocket!("languages/english_2026-10/embeddings/javert.safetensors", 6145848, "2bfe465c053195e9650cbdee889de3c941971ced3f2c69f71ad3e91cde202948")),
        "jean" => Some(pocket!("languages/english_2026-10/embeddings/jean.safetensors", 6096696, "61a8e5b72bdffc69d58b6dc070e0b2e46ad9fc70c420916ab19f40fe111287ec")),
        "fantine" => Some(pocket!("languages/english_2026-10/embeddings/fantine.safetensors", 6440760, "2c3cde0d2324a9bf4d77dc28f9bfb9fe78e8e1f8c29a412f035fb4855b09fda3")),
        "cosette" => Some(pocket!("languages/english_2026-10/embeddings/cosette.safetensors", 6244152, "5f0a7ce2562a9320f026bd0694c8cc18f14e8140795f46e08eddb4f1fd410aed")),
        "eponine" => Some(pocket!("languages/english_2026-10/embeddings/eponine.safetensors", 6932280, "ea923ff050147966af1c7ebd0978fd16f099ead813dfcd1fd2f927d709307f50")),
        "azelma" => Some(pocket!("languages/english_2026-10/embeddings/azelma.safetensors", 7178040, "3073cbb90cd659fbfe15aa38449ddd4588c6d6c1a1de64fa36422bbb95f96b4e")),
        "anna" => Some(pocket!("languages/english_2026-10/embeddings/anna.safetensors", 7620408, "626a19a37e3cbf5cac1e6893748c3f0dd2081b26b1ce787ae0deb42cb1ddb7f6")),
        "vera" => Some(pocket!("languages/english_2026-10/embeddings/vera.safetensors", 6686520, "fe136ebb9c88b65803e73ab8fc04fcc7faaa5aa790559bdab3d2382826eea44a")),
        "charles" => Some(pocket!("languages/english_2026-10/embeddings/charles.safetensors", 6195000, "007c66f069aa3a564139974e5d4e1e1902ae95d91e76963bee64f4309a75cf8f")),
        "paul" => Some(pocket!("languages/english_2026-10/embeddings/paul.safetensors", 6833976, "940ebd4c051aec0a9f7802f5ba36f3265be68029f5ae01c4b1322d50cfb4e03d")),
        "george" => Some(pocket!("languages/english_2026-10/embeddings/george.safetensors", 5900088, "566330f66e20f95efd4fbea1e399e26dd84cf8e3ab1606e0114604e473dbc9fd")),
        "mary" => Some(pocket!("languages/english_2026-10/embeddings/mary.safetensors", 5949240, "fc75f7c7cefa8c0b1957ac564037dfaac053dd067ceeffff27982f87314b5a35")),
        "jane" => Some(pocket!("languages/english_2026-10/embeddings/jane.safetensors", 7325496, "f802b7b0ce91578dc5448e1cdf4827695e64a34cc6b2f95989dc335082522887")),
        "michael" => Some(pocket!("languages/english_2026-10/embeddings/michael.safetensors", 7128888, "9f6538650ed3b664ab847d05244f51f04db22ce7ea00e2b285f51d91d6308ce0")),
        "eve" => Some(pocket!("languages/english_2026-10/embeddings/eve.safetensors", 6145848, "4444e6c2671a068ce385bba95fa6dd079e6432e51979ad1bfccd48d618363412")),
        "bill_boerst" => Some(pocket!("languages/english_2026-10/embeddings/bill_boerst.safetensors", 6539064, "a4510681c5ca6ac978b9fee83fc8a0d6569f7627b380caab0c5d23c53e4c0607")),
        "peter_yearsley" => Some(pocket!("languages/english_2026-10/embeddings/peter_yearsley.safetensors", 3639088, "f0eb3f23bb8e2ce5203a27ee4369ebeba07eda564cecebd84ccbdb4d9507cbca")),
        "stuart_bell" => Some(pocket!("languages/english_2026-10/embeddings/stuart_bell.safetensors", 5064504, "5f1131db588c711127179a65f9eaaeb23b1ff0f5d460352e066c447858abdeb8")),
        "caro_davy" => Some(pocket!("languages/english_2026-10/embeddings/caro_davy.safetensors", 5064504, "90309a130521328aa79f33b5ccc6008ba26163f621967455c0ed5c7b9e2854fd")),
        "giovanni" => Some(pocket!("languages/english_2026-10/embeddings/giovanni.safetensors", 4130608, "8a5c588994534e440928faf89b441167edcfecd627b5c2198b89202c7968a45f")),
        "lola" => Some(pocket!("languages/english_2026-10/embeddings/lola.safetensors", 5457720, "52cd47116d987f6d938ae2450eacaeda93ac26d897325939d6db806383bfd19a")),
        "juergen" => Some(pocket!("languages/english_2026-10/embeddings/juergen.safetensors", 6096696, "9ef4461c8ba702d1928ae5e75272035a7117efccf6c9fa2378b1da92b252f78f")),
        "rafael" => Some(pocket!("languages/english_2026-10/embeddings/rafael.safetensors", 6244152, "3d9879cf9bf95984ad6de1518e48de5a1165385690c0e98f075210cab61a2296")),
        "daan" => Some(pocket!("languages/english_2026-10/embeddings/daan.safetensors", 3884848, "7e9ecbae4bb8ec35e0b7ae2f29fa3e1791c53d6435c2033bce63c490ba0cdc18")),
        "estelle" => Some(pocket!("languages/english_2026-10/embeddings/estelle.safetensors", 7571256, "20c008682e0ffff57fc642fa8c61f711b1789bd0f42c50d0d0c5e55ae09fbc67"))
    }
    ENGLISH_2026_09_2: ("pocket-tts:english_2026-09_2", "xn", Synth::Pocket("base"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_2026-09_2/model.safetensors", 219029196, "e106c451108e066119f070eb7cf6c9ff4a2ad93f3bf04c9914cc94c66b7a4eeb")
    ] {
        "alba" => Some(pocket!("languages/english_2026-09_2/embeddings/alba.safetensors", 6244152, "4206b7194018c7e345e5cfd99f147caad36285df858ea153d0188c40d9f261e5")),
        "marius" => Some(pocket!("languages/english_2026-09_2/embeddings/marius.safetensors", 6244152, "6fd2496993221be51edc027820fa465b67221d7e369b8caeab40076040d561dd")),
        "javert" => Some(pocket!("languages/english_2026-09_2/embeddings/javert.safetensors", 6145848, "f60f4603404152370ae5ad4d01fa9ad3e1afd3a5df6122aa3dd88ed95fbfd6f8")),
        "jean" => Some(pocket!("languages/english_2026-09_2/embeddings/jean.safetensors", 6096696, "2d720746d3f2ec131b4dd67c0b101af7a7006798511bb975c707788e9a2467fc")),
        "fantine" => Some(pocket!("languages/english_2026-09_2/embeddings/fantine.safetensors", 6440760, "a1803e41334934b199f4c7a2a4cec1069a75c0b3cb100e3cc3b5e76f0b07dd9e")),
        "cosette" => Some(pocket!("languages/english_2026-09_2/embeddings/cosette.safetensors", 6244152, "ee63b91d4614e939fa5eb24df8c43de367c552dfd60c1c6b61582a859e25298a")),
        "eponine" => Some(pocket!("languages/english_2026-09_2/embeddings/eponine.safetensors", 6932280, "897d1d697e433f4ac1f0a8957fd2d69b073e316935c681fe488a7bf63a2b9a7b")),
        "azelma" => Some(pocket!("languages/english_2026-09_2/embeddings/azelma.safetensors", 7178040, "cc09e106a1acf5fe0b4c5de61b2b7686080b7bab853f9c11bfef219801bf3126")),
        "anna" => Some(pocket!("languages/english_2026-09_2/embeddings/anna.safetensors", 7620408, "4f1a928fc92ae04367324cc5d880745c1e6680bd56bf99e5d26a1e80c2cff421")),
        "vera" => Some(pocket!("languages/english_2026-09_2/embeddings/vera.safetensors", 6686520, "6deb7eb7606810edbba1c9639376d6750a8f441e464e279c43341debf5c29765")),
        "charles" => Some(pocket!("languages/english_2026-09_2/embeddings/charles.safetensors", 6195000, "21806203b56a8ee954b66a33fcdea636c67cd54760f20f12f7586062d9455337")),
        "paul" => Some(pocket!("languages/english_2026-09_2/embeddings/paul.safetensors", 6833976, "02b77e48b791c7ece818d7f85b98459bc8dc035104e6327635053ffb56898050")),
        "george" => Some(pocket!("languages/english_2026-09_2/embeddings/george.safetensors", 5900088, "fc5ff4439cbbb532b69d2762524b55844e03352102f13376f2fa00443bc04090")),
        "mary" => Some(pocket!("languages/english_2026-09_2/embeddings/mary.safetensors", 5949240, "f05824557190fe66e39837337d65c6c400aa54920bae316e1245eeb4cd447b8b")),
        "jane" => Some(pocket!("languages/english_2026-09_2/embeddings/jane.safetensors", 7325496, "495ff63b1757ceb68a7a8e2d369b780e9d60dcd98a25ef784e246c65c9af4d90")),
        "michael" => Some(pocket!("languages/english_2026-09_2/embeddings/michael.safetensors", 7128888, "188f29bf53aca645d77accd44455b494a28e17d94b1658fbaec80f679371ad13")),
        "eve" => Some(pocket!("languages/english_2026-09_2/embeddings/eve.safetensors", 6145848, "d31289743fdf306517925afb91e99c27b4d336c127013d2c4d1212791a41cf37")),
        "bill_boerst" => Some(pocket!("languages/english_2026-09_2/embeddings/bill_boerst.safetensors", 6539064, "063b245f60f682a2403e4c61d2e8754e0a2916d75b2cd515cc97355a9e7a10a8")),
        "peter_yearsley" => Some(pocket!("languages/english_2026-09_2/embeddings/peter_yearsley.safetensors", 3639088, "7410cc6531929ea0ea7daa3a3f083a78239701df31acc60583172585a9304c3e")),
        "stuart_bell" => Some(pocket!("languages/english_2026-09_2/embeddings/stuart_bell.safetensors", 5064504, "6ccec2880941cd132a9997798c8b0350d3dd547c890e45024873a85b017e5b39")),
        "caro_davy" => Some(pocket!("languages/english_2026-09_2/embeddings/caro_davy.safetensors", 5064504, "971a47f7e655e4e377915b2862f2b1242aa4f27659ed936c85387bc2dfe17595")),
        "giovanni" => Some(pocket!("languages/english_2026-09_2/embeddings/giovanni.safetensors", 4130608, "abe83e91cc6984dc7d8ae1362fe4282ec095198087db7c2519f7a42dae2d9630")),
        "lola" => Some(pocket!("languages/english_2026-09_2/embeddings/lola.safetensors", 5457720, "5be565a67bc85610d7b1d0a44fb7fb658d5d324504a4341a619ef1641f363503")),
        "juergen" => Some(pocket!("languages/english_2026-09_2/embeddings/juergen.safetensors", 6096696, "1382e92abb0abf4cd531d33d1ad4e6db0c9ebd10ab1b1533421e151f14190450")),
        "rafael" => Some(pocket!("languages/english_2026-09_2/embeddings/rafael.safetensors", 6244152, "ce295d539693b6ee3b4dc592e186661502392ceb5e403759a18c3c32acc38dd1")),
        "daan" => Some(pocket!("languages/english_2026-09_2/embeddings/daan.safetensors", 3884848, "2241724e629acd348f2c810b587441812f1412262b6244378db5f73af430c8ac")),
        "estelle" => Some(pocket!("languages/english_2026-09_2/embeddings/estelle.safetensors", 7571256, "c6d0487d2a3e3d830b5dc3595ee9804df4920d87beb6dca042d769474e34db75"))
    }
    ENGLISH_2026_09: ("pocket-tts:english_2026-09", "xn", Synth::Pocket("base"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_2026-09/model.safetensors", 219029196, "916ccd2686e9311cb40054893a3c4284393d658825ffc714a276f3e9b152344f")
    ] {
        "alba" => Some(pocket!("languages/english_2026-09/embeddings/alba.safetensors", 6244152, "f4ef888dd98a4a2a1650dbc8da739b59faa7b3370e9d71b5e3e6da551b926778")),
        "marius" => Some(pocket!("languages/english_2026-09/embeddings/marius.safetensors", 6244152, "2efac8a3e52d33abf3b32f39405d9afbd86ff7c310c30f9a679145b83d8fdc35")),
        "javert" => Some(pocket!("languages/english_2026-09/embeddings/javert.safetensors", 6145848, "7158856c1101b67f6247a7468da704ca11c6cbbfae2f67a1300d037298531cf8")),
        "jean" => Some(pocket!("languages/english_2026-09/embeddings/jean.safetensors", 6096696, "ad55b5233d5f9d26464156786f13c1696275f7026502f2f59738d9f7053251a6")),
        "fantine" => Some(pocket!("languages/english_2026-09/embeddings/fantine.safetensors", 6440760, "633b710f49d3ebdc74397857aabe82cd9ddae596bf56c46a5f28ea51d8671e12")),
        "cosette" => Some(pocket!("languages/english_2026-09/embeddings/cosette.safetensors", 6244152, "74974187a3ec85d8639360bebd84f293fa8213215dd10d53a1fbb75b8828be9c")),
        "eponine" => Some(pocket!("languages/english_2026-09/embeddings/eponine.safetensors", 6932280, "6279ef23f7af416ff47187485563288420b9511a0e73c6da8f485a63f71a045e")),
        "azelma" => Some(pocket!("languages/english_2026-09/embeddings/azelma.safetensors", 7178040, "42689e30074f16d379ec6faa3bcd3257bb77e8c6f60e2d81209e30b731b84d83")),
        "anna" => Some(pocket!("languages/english_2026-09/embeddings/anna.safetensors", 7620408, "4bd9d737906d278913736687bc5527e3a1691e663f29ccd2ebe07e9cc22b48ce")),
        "vera" => Some(pocket!("languages/english_2026-09/embeddings/vera.safetensors", 6686520, "8f7baa0345fb8387294e06c67d65e0e85e707856eac81c3d2ed71813470c9253")),
        "charles" => Some(pocket!("languages/english_2026-09/embeddings/charles.safetensors", 6195000, "f854fc8dcee9d6cc26b6353591352763fcf4a00157f36215c98bca218a094238")),
        "paul" => Some(pocket!("languages/english_2026-09/embeddings/paul.safetensors", 6833976, "13a59c6c9196e9f1fcc25a045963de33903ce6a57a7b23c6f4327bb80bc296ee")),
        "george" => Some(pocket!("languages/english_2026-09/embeddings/george.safetensors", 5900088, "4ff8f22ab9aa834c718c458890eddd6c2983b35560f7c0df2f14956fe0c56ccb")),
        "mary" => Some(pocket!("languages/english_2026-09/embeddings/mary.safetensors", 5949240, "4bdbd17a7ec28a8d4cbd3b7b187dd074bae9cc3084647ff86e923dd6fe1641d5")),
        "jane" => Some(pocket!("languages/english_2026-09/embeddings/jane.safetensors", 7325496, "978c758fb2d41ec1122b5b8a3e2c02f90c799912f713e3381e99418020392d80")),
        "michael" => Some(pocket!("languages/english_2026-09/embeddings/michael.safetensors", 7128888, "c97ef9ae10a480511ab256e8cd1c2acc35cbb257b2d96c60e79b0a62960a75fc")),
        "eve" => Some(pocket!("languages/english_2026-09/embeddings/eve.safetensors", 6145848, "474048b51b43bfb9dbe871598938406cade3c6fdb7b92d37a62657716fbfd0f9")),
        "bill_boerst" => Some(pocket!("languages/english_2026-09/embeddings/bill_boerst.safetensors", 6539064, "e257b4e32aee9e857e55c8b4828135118dea2f1c2366c16218fde49dc5b28b9a")),
        "peter_yearsley" => Some(pocket!("languages/english_2026-09/embeddings/peter_yearsley.safetensors", 3639088, "41dc0b97ad63ea4cf2930b7edc63f80cbd8e8e6f024a57fb824fc2a7256f735f")),
        "stuart_bell" => Some(pocket!("languages/english_2026-09/embeddings/stuart_bell.safetensors", 5064504, "d4377742107d7194c8d921cc36e9fe78d953882d5eec990b134f8a8dfc16cdd9")),
        "caro_davy" => Some(pocket!("languages/english_2026-09/embeddings/caro_davy.safetensors", 5064504, "3691df804c8c4b8be8e6998da945b633367979ce88511c62c41503f9fdcd67ac")),
        "giovanni" => Some(pocket!("languages/english_2026-09/embeddings/giovanni.safetensors", 4130608, "447b5f68e2116ffa1b6d307ac945072a89b9d16a5817772ff753ef74d1b99d65")),
        "lola" => Some(pocket!("languages/english_2026-09/embeddings/lola.safetensors", 5457720, "dc5ad20f6df4efbe5647cfeb8d2679b9fd4fe68243f46ab156388039615238c5")),
        "juergen" => Some(pocket!("languages/english_2026-09/embeddings/juergen.safetensors", 6096696, "77d09d0877a22051b3a2ed5bf74f968ece99062a07cea669503e0d40f6b1c4b6")),
        "rafael" => Some(pocket!("languages/english_2026-09/embeddings/rafael.safetensors", 6244152, "38bb3dd75e9cd558e44a90188e2602a928daf31c7df40cef68cce8c6f1f1ab66")),
        "daan" => Some(pocket!("languages/english_2026-09/embeddings/daan.safetensors", 3884848, "95724ad5f256dd17711d27219c1575e954da3be1ee2f00ab3ee8cd899effe93a")),
        "estelle" => Some(pocket!("languages/english_2026-09/embeddings/estelle.safetensors", 7571256, "bf4626ec6f2160353e2d9614ad09849c696ef99c5d88b3db5d891eb4b37650f0"))
    }
    ENGLISH_2026_09_24L: ("pocket-tts:english_2026-09_24l", "xn", Synth::Pocket("deep"), &["en"], 3) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_2026-09_24l/model.safetensors", 1304206614, "fc47778f1b4784638ce10a9417710607491dd765cd726e292ed24471fbbaff7a")
    ] {
        "alba" => Some(pocket!("languages/english_2026-09_24l/embeddings/alba.safetensors", 24976728, "23305fad273b37be7ff3b17770b80ce2e0e0aa5edf153ecfd6cf5217de6dd489")),
        "marius" => Some(pocket!("languages/english_2026-09_24l/embeddings/marius.safetensors", 24976728, "a4c0fcd50f6dd5ec852dafe791ff735377297d062eb6bc9557c8cf3b46f91a5d")),
        "javert" => Some(pocket!("languages/english_2026-09_24l/embeddings/javert.safetensors", 24583512, "1ff001c39d7df8b57df8e5fde940ca4f386653fd42450e0d290034c208d271c2")),
        "jean" => Some(pocket!("languages/english_2026-09_24l/embeddings/jean.safetensors", 24386904, "d90b84637c9658141755a26fc12552d51261dc6c719f03d4994dfe805ac43bff")),
        "fantine" => Some(pocket!("languages/english_2026-09_24l/embeddings/fantine.safetensors", 25763160, "9f69167260950129a62f8b81f92c3252c8b6599eab7b2da079db0ed888546910")),
        "cosette" => Some(pocket!("languages/english_2026-09_24l/embeddings/cosette.safetensors", 24976728, "6bb7f7b2f6c1e29de3403f755061c588a9f759f71ffa80d48c61c174fda7b4da")),
        "eponine" => Some(pocket!("languages/english_2026-09_24l/embeddings/eponine.safetensors", 27729248, "3e8cd76945612624ab8467900df57d112a9ba55ed915a1b76cb463a86099c435")),
        "azelma" => Some(pocket!("languages/english_2026-09_24l/embeddings/azelma.safetensors", 28712288, "a4e64a879bc1f8de1a5fe011e9d8bab2b22b5c234f12706fc854119a11957bb6")),
        "anna" => Some(pocket!("languages/english_2026-09_24l/embeddings/anna.safetensors", 30481760, "6b5966b960d46ab36661f8a3d434bf345ccb6ad3e325fcb2083cd68968a2c591")),
        "vera" => Some(pocket!("languages/english_2026-09_24l/embeddings/vera.safetensors", 26746208, "22e4d41abc70a44cd4603d3385e60874cb59329458ff526f32a174716e8e57bd")),
        "charles" => Some(pocket!("languages/english_2026-09_24l/embeddings/charles.safetensors", 24780120, "a4a16364349315b141d1995f93d9d2b959f4e54ede641dc80d77ef1145d2a689")),
        "paul" => Some(pocket!("languages/english_2026-09_24l/embeddings/paul.safetensors", 27336032, "318783a913b3920da19203683830e4c981cfa8a36835f4dd8b345f9d598241c6")),
        "george" => Some(pocket!("languages/english_2026-09_24l/embeddings/george.safetensors", 23600472, "7422a0b5bc7001566b826a6ef4338d2cbe612aeb274213ff2a76c90a014c1dd7")),
        "mary" => Some(pocket!("languages/english_2026-09_24l/embeddings/mary.safetensors", 23797080, "425d7f19283700fca7541b83a78ed7caba8399810607c4631b813ca3d7e03acb")),
        "jane" => Some(pocket!("languages/english_2026-09_24l/embeddings/jane.safetensors", 29302112, "b7c3a5b8f17f3093af640483a9e024666725abc9aee511e9de9394bd8823c987")),
        "michael" => Some(pocket!("languages/english_2026-09_24l/embeddings/michael.safetensors", 28515680, "c2a1d8fd6b192d69a0db9425d9dab8532fe44749360d6f04f161a97646fda2a7")),
        "eve" => Some(pocket!("languages/english_2026-09_24l/embeddings/eve.safetensors", 24583512, "7871b3f32a626d48b5fbc875c20ae5148794ba2e67a9f6c3be0bdef5afd5e769")),
        "bill_boerst" => Some(pocket!("languages/english_2026-09_24l/embeddings/bill_boerst.safetensors", 26156376, "c65a91ce318b251c1087a0cd781201468a5860eeac9a0e6b11e5c6920208c6ff")),
        "peter_yearsley" => Some(pocket!("languages/english_2026-09_24l/embeddings/peter_yearsley.safetensors", 14556464, "d8c513ae5b96c1c0c68b599b12b0793b73c4f114987d807d728b0b177206c18c")),
        "stuart_bell" => Some(pocket!("languages/english_2026-09_24l/embeddings/stuart_bell.safetensors", 20258136, "20e1072f2208d6f60a5c9f143d26b3fb0bbc97dea50b00a0ad0d3cce1502a649")),
        "caro_davy" => Some(pocket!("languages/english_2026-09_24l/embeddings/caro_davy.safetensors", 20258136, "c0c55ba9eeb0fcdf92a9922c53653b5bc61b2edda1b8be767f8b57dcf4054531")),
        "giovanni" => Some(pocket!("languages/english_2026-09_24l/embeddings/giovanni.safetensors", 16522552, "3c1bd37d1fa1391d532fece5c4a53ab0e8a1f02aa1568b8b75e1d7786ed45fa5")),
        "lola" => Some(pocket!("languages/english_2026-09_24l/embeddings/lola.safetensors", 21831000, "f89f164d78f4f7b6c70bd0e6433c4371299066c10ee5f27d3e77fcfe612eaee0")),
        "juergen" => Some(pocket!("languages/english_2026-09_24l/embeddings/juergen.safetensors", 24386904, "dfd1c211cd199832e4044a45aa6836f3d52673470d6f3ad922f2ac28f1679f8f")),
        "rafael" => Some(pocket!("languages/english_2026-09_24l/embeddings/rafael.safetensors", 24976728, "099de1354b7e4efc4ff15d86487857e6e53c312d30a7bfb40be8d10a39c7ceef")),
        "daan" => Some(pocket!("languages/english_2026-09_24l/embeddings/daan.safetensors", 15539512, "6db8ee18c5f687cb2f450d5fa74c1a8dc2c038f39a8b89fb4a435bd0102a93fc")),
        "estelle" => Some(pocket!("languages/english_2026-09_24l/embeddings/estelle.safetensors", 30285152, "54778ee5e226df72e652fa8e9b5af612a1ce1b1a52ce1fb4888c04fa79b6c923"))
    }
    ENGLISH_DRIFTING_26_09: ("pocket-tts:english_drifting_26-09", "xn", Synth::Pocket("drift"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_drifting_26-09/model.safetensors", 217448348, "2aefba9c907ac3396543810e1a8a76dea1dae41cdcbc70a42117d6cdffae17ce")
    ] {
        "alba" => Some(pocket!("languages/english_drifting_26-09/embeddings/alba.safetensors", 6195000, "c4b3ecd97dd76b6bc8a3998e68f4bd2476a5dce92a731cc961b6d5a4a0859473")),
        "marius" => Some(pocket!("languages/english_drifting_26-09/embeddings/marius.safetensors", 6195000, "d2aa0f747b097a5d5dabdf76001a62143760ffae755b1b1766cc8c00c4eb1a5c")),
        "javert" => Some(pocket!("languages/english_drifting_26-09/embeddings/javert.safetensors", 6195000, "9bf0591ddc552648e62d03a15b2bdca73d21de907c7b3dd65c795ecf9571c6c1")),
        "jean" => Some(pocket!("languages/english_drifting_26-09/embeddings/jean.safetensors", 6195000, "7ef660c1265f23a0556b5f576e8a8e91a0f567222973f4893275cc3cebc1b06c")),
        "fantine" => Some(pocket!("languages/english_drifting_26-09/embeddings/fantine.safetensors", 6539064, "39fc53a081cc63cba3392aaee6c9c85b569d52b5f0ecc74e9e7768693cb158ee")),
        "cosette" => Some(pocket!("languages/english_drifting_26-09/embeddings/cosette.safetensors", 6195000, "2190cb5839ef36b73220391de95ff4452eb05c4c5cd1d6a8580b70874599f6c2")),
        "eponine" => Some(pocket!("languages/english_drifting_26-09/embeddings/eponine.safetensors", 6932280, "f7b20fdf62426b500e05e44bf499be9801d08261818eedd5718e3816506a373b")),
        "azelma" => Some(pocket!("languages/english_drifting_26-09/embeddings/azelma.safetensors", 7964472, "f04a125d02a7957ce01a8b0ae19e6b90bd7a6d847483b5e4961f2a33cf398a34")),
        "anna" => Some(pocket!("languages/english_drifting_26-09/embeddings/anna.safetensors", 7817016, "b6837cf1820ce1043bce7d9488cc5e8bd73ac512b777abbdce5658464882512f")),
        "vera" => Some(pocket!("languages/english_drifting_26-09/embeddings/vera.safetensors", 6735672, "6a81706428f8459b77a14da223c4bcae3c2b6c2a1f34329a7fe4ec13bc7ff866")),
        "charles" => Some(pocket!("languages/english_drifting_26-09/embeddings/charles.safetensors", 6195000, "0b1703502fc3d12d47df793221a1c3993feb9ac87e36a65e52d39d627442ac25")),
        "paul" => Some(pocket!("languages/english_drifting_26-09/embeddings/paul.safetensors", 6981432, "ea6c340a2b3f6ca5ea3fcde4112e04bf189fbbf35c810ea570c71bba759ca358")),
        "george" => Some(pocket!("languages/english_drifting_26-09/embeddings/george.safetensors", 6244152, "9488e52f813f1352b199982942c65e451684f27ba87e906c692a1cfb2817d2d6")),
        "mary" => Some(pocket!("languages/english_drifting_26-09/embeddings/mary.safetensors", 6195000, "63c01c5b30bf78f896082cb15ef1ef14ebc71b407e4719763b9da7985c3c935a")),
        "jane" => Some(pocket!("languages/english_drifting_26-09/embeddings/jane.safetensors", 7374648, "d1dff33451b6237afc836aa9d9684fdab1d219c07a3b3f2555cb60a49af8a24d")),
        "michael" => Some(pocket!("languages/english_drifting_26-09/embeddings/michael.safetensors", 7276344, "18e6dd8c308be98749e33d1ee6c095a49fd3310728258e2fd50969d150e7a95e")),
        "eve" => Some(pocket!("languages/english_drifting_26-09/embeddings/eve.safetensors", 6539064, "686c39a581db32ddd5370be5678c95c2feba213b7d6c14b807e16c1712654ef9")),
        "bill_boerst" => Some(pocket!("languages/english_drifting_26-09/embeddings/bill_boerst.safetensors", 6735672, "56502d425c4bd022f30ace035b326d49935cb1d34bf622e70292f941e504e432")),
        "peter_yearsley" => Some(pocket!("languages/english_drifting_26-09/embeddings/peter_yearsley.safetensors", 3737392, "e615b7787a2644ffa7bb546b7a4c71a655612dcc902f80561c5852682d73e41f")),
        "stuart_bell" => Some(pocket!("languages/english_drifting_26-09/embeddings/stuart_bell.safetensors", 5261112, "59ddc0024e227c33282ca4461ef56ea1eacf17e8874f4cfe086224f586a896ac")),
        "caro_davy" => Some(pocket!("languages/english_drifting_26-09/embeddings/caro_davy.safetensors", 5261112, "019153c222fbb5df5fe0b51247274a1771f9bbce5e13c6acb2db771b19c678d9")),
        "giovanni" => Some(pocket!("languages/english_drifting_26-09/embeddings/giovanni.safetensors", 4622128, "545507947c6227612e7953368bd8d15ce1bcb7606089954e04b165f7d787bd72")),
        "lola" => Some(pocket!("languages/english_drifting_26-09/embeddings/lola.safetensors", 5949240, "ec9ad5c96aac4174b5a5bdc6df7534222ea1cdf364add425fdfd1562f2bd3aad")),
        "juergen" => Some(pocket!("languages/english_drifting_26-09/embeddings/juergen.safetensors", 6244152, "b2deb3b0d3494a00dedf13fa4c9af16388dac0f3f2b91bc3552afd1bdb0ddb8e")),
        "rafael" => Some(pocket!("languages/english_drifting_26-09/embeddings/rafael.safetensors", 6195000, "2a7c9ea75ea2e00bae7ff8898979341842f01c51b5464e8b2284ba575f75cd5f")),
        "daan" => Some(pocket!("languages/english_drifting_26-09/embeddings/daan.safetensors", 4228912, "d0818dcea0ce7f6dd02dd6a6cb135ecfa73ce0524acb46d4df5444f78741b06f")),
        "estelle" => Some(pocket!("languages/english_drifting_26-09/embeddings/estelle.safetensors", 8259384, "01df931d21d47be3261f8872edef25c9b6a2355ac18fc2f9acb90f9220bbc8ab"))
    }
    ENGLISH_2026_04: ("pocket-tts:english_2026-04", "xn", Synth::Pocket("base"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_2026-04/model.safetensors", 219029196, "be9c6b4876d3f30740a8225dfcaa2e43dc4aeb753c15272735bee16bbb4abb0a")
    ] {
        "alba" => Some(pocket!("languages/english_2026-04/embeddings/alba.safetensors", 6244152, "1b704240aa9da36ab32ac05c46a8a9172031c82bc07dbab9df834f0063b24985")),
        "marius" => Some(pocket!("languages/english_2026-04/embeddings/marius.safetensors", 6244152, "e919b89ed4f621728f925071b9a26f249dc716fe5b795df4c4e99d2fe1a3d8de")),
        "javert" => Some(pocket!("languages/english_2026-04/embeddings/javert.safetensors", 6145848, "729e20a1c9b878805c092732c8a1717abbd5bb1963fee2e193ab47812d728bea")),
        "jean" => Some(pocket!("languages/english_2026-04/embeddings/jean.safetensors", 6096696, "78c958982cc25035b8345435b497c4ee936dcff6a0a1e1af22c33cffe85c6b50")),
        "fantine" => Some(pocket!("languages/english_2026-04/embeddings/fantine.safetensors", 6440760, "8fcf73ceef62f2bc37a1d5e35b9262f4151984bbd400ff1384a68244e6375a4e")),
        "cosette" => Some(pocket!("languages/english_2026-04/embeddings/cosette.safetensors", 6244152, "bfb41910c32bb4e8a3d9e4d9583515f97ff427b7b955fc4ae46e6157910c6d72")),
        "eponine" => Some(pocket!("languages/english_2026-04/embeddings/eponine.safetensors", 6932280, "a132818b4e12e26338b54f388422d13d33d35c37848e92d0d53930707d57a8bd")),
        "azelma" => Some(pocket!("languages/english_2026-04/embeddings/azelma.safetensors", 7178040, "fc41bb9f6f2c692b17d30cf819f7c3a83dd1d70b1effc6728f77527d69941802")),
        "anna" => Some(pocket!("languages/english_2026-04/embeddings/anna.safetensors", 7620408, "92f4b37a71003bedbae4d61521fd0102120b72c779e76d968a366b815a806b48")),
        "vera" => Some(pocket!("languages/english_2026-04/embeddings/vera.safetensors", 6686520, "38e4a2417edf921447b31cca52cd3d4156bd6125c4f7f56336aa86ff1229e8ae")),
        "charles" => Some(pocket!("languages/english_2026-04/embeddings/charles.safetensors", 6195000, "15a6ff153b201b064a12690c35645e2b2d498ad16bd558d4430471b9484a6691")),
        "paul" => Some(pocket!("languages/english_2026-04/embeddings/paul.safetensors", 6833976, "2921c95af310a22a3e1932f43667a7fdcc7cfcb8ad77f47dcc618fd78c01608b")),
        "george" => Some(pocket!("languages/english_2026-04/embeddings/george.safetensors", 5900088, "8e512e6a701bdb870dcbd5964ed9440b6eba946a2fb65f177e97df5cb44dda90")),
        "mary" => Some(pocket!("languages/english_2026-04/embeddings/mary.safetensors", 5949240, "b9f9110fc47d391d3de0797d47794151c9998fdbed204c1d44f701f675206c61")),
        "jane" => Some(pocket!("languages/english_2026-04/embeddings/jane.safetensors", 7325496, "cfe5171ac25870212b49c935b6048507167e2462e8620a5d74f1113404d0131e")),
        "michael" => Some(pocket!("languages/english_2026-04/embeddings/michael.safetensors", 7128888, "db5d634880c32f1865d3322471c5ba577dacc34be4b6337e923ef2888c311a4c")),
        "eve" => Some(pocket!("languages/english_2026-04/embeddings/eve.safetensors", 6145848, "3f4bf7f75c51588dfd8b4f16ba69bdb0edf41f13e33486bcfb653461343b8342")),
        "bill_boerst" => Some(pocket!("languages/english_2026-04/embeddings/bill_boerst.safetensors", 6539064, "8c3ebe6255b731079e91ce89fc2f660003d05ba3617fb999643c7a3b19828ec0")),
        "peter_yearsley" => Some(pocket!("languages/english_2026-04/embeddings/peter_yearsley.safetensors", 3639088, "f7bd3195f441dc6271ef21d6ac9b39bab0348ba5f125643f5df85dfb306eb065")),
        "stuart_bell" => Some(pocket!("languages/english_2026-04/embeddings/stuart_bell.safetensors", 5064504, "23dcab1ec99aa4553b38423ea2d97c1a602d349f394bed8ad592ca057ad85d8d")),
        "caro_davy" => Some(pocket!("languages/english_2026-04/embeddings/caro_davy.safetensors", 5064504, "e78ef6120dd1f6f15541effbce5cc89d7daa67ad1ccedde946df11b456f5cf11")),
        "giovanni" => Some(pocket!("languages/english_2026-04/embeddings/giovanni.safetensors", 4130608, "b3ca93a66060bd62e930c5e63af1bd33a1775e2fd57b701a12dc506775ac9222")),
        "lola" => Some(pocket!("languages/english_2026-04/embeddings/lola.safetensors", 5457720, "4f5e07073fee30515af0246b7956167a3506094984ea3bc45618791b1467e176")),
        "juergen" => Some(pocket!("languages/english_2026-04/embeddings/juergen.safetensors", 6096696, "91c5abd88ed08aff7231c1856fcbc2ba27b9a241113a04cae85ea874f4428a81")),
        "rafael" => Some(pocket!("languages/english_2026-04/embeddings/rafael.safetensors", 6244152, "295cd742bd223d2b4ec92b830c97ce2d68a64b71f475ce38ec88f38ee7930cad")),
        "daan" => Some(pocket!("languages/english_2026-04/embeddings/daan.safetensors", 3884848, "71aac287208892001e738b02c4238c56c2f69854e6a1bfb1720ca6a9aa570731")),
        "estelle" => Some(pocket!("languages/english_2026-04/embeddings/estelle.safetensors", 7571256, "8f72dedcc6c5d396fa42174d570bc046498f1d4cc9088bf2a6f8fe8832418c75"))
    }
    ENGLISH_2026_04_24L: ("pocket-tts:english_2026-04_24l", "xn", Synth::Pocket("deep"), &["en"], 3) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_2026-04_24l/model.safetensors", 1304206614, "910f50c4a24cb813d00f0b8e825089aecbee95da36f8f1a63ddc03f6d244e6cb")
    ] {
        "alba" => Some(pocket!("languages/english_2026-04_24l/embeddings/alba.safetensors", 24976728, "83c0a1e0f1e39c036a2c78447c93db64045c4795771953c36390b81168dfcd40")),
        "marius" => Some(pocket!("languages/english_2026-04_24l/embeddings/marius.safetensors", 24976728, "79c61f0461f69c3ee350b831765b064ea5a21b0f26b981b1a65cad9dc6181db9")),
        "javert" => Some(pocket!("languages/english_2026-04_24l/embeddings/javert.safetensors", 24583512, "37386d1908bae66a56d29909fb0003a4467995fc7022bdb674a80010f2107e24")),
        "jean" => Some(pocket!("languages/english_2026-04_24l/embeddings/jean.safetensors", 24386904, "e1733d74561889ee4ff89ef84ba5cb54345b960b8a9923fa9dd248a4ccb76a4e")),
        "fantine" => Some(pocket!("languages/english_2026-04_24l/embeddings/fantine.safetensors", 25763160, "02966356c8355ae5370d9556b370dd29bd859ac056331bba6aafe7fdefb92d52")),
        "cosette" => Some(pocket!("languages/english_2026-04_24l/embeddings/cosette.safetensors", 24976728, "9e2eb046c6f8d1e1058df87b9193f703a9b8016ad8acb9ce22a8df73899cdecd")),
        "eponine" => Some(pocket!("languages/english_2026-04_24l/embeddings/eponine.safetensors", 27729248, "d7d177d925ec59b35733236ff4e8d21db05dc892b593ed4e3d05176e77ce2908")),
        "azelma" => Some(pocket!("languages/english_2026-04_24l/embeddings/azelma.safetensors", 28712288, "5c7d825317487adbc27d58f7dfc0f438ea9f831dec679b9e2497b4095509e030")),
        "anna" => Some(pocket!("languages/english_2026-04_24l/embeddings/anna.safetensors", 30481760, "e0f855958d8766885119bc5847ee06a254e450a3e8f2d10ee1eea82a92bac677")),
        "vera" => Some(pocket!("languages/english_2026-04_24l/embeddings/vera.safetensors", 26746208, "cb57d55d710807549bc365327245c17ab854203d5834541ba1c82e4e6a64fd49")),
        "charles" => Some(pocket!("languages/english_2026-04_24l/embeddings/charles.safetensors", 24780120, "6d66f1acd00e6185c063d94192c19540f0bd3aace9258da4ba5f64aff49b7041")),
        "paul" => Some(pocket!("languages/english_2026-04_24l/embeddings/paul.safetensors", 27336032, "973f2b64533e65c3539103b1e20130609320c005d6c632750ff6e698d4d6bacb")),
        "george" => Some(pocket!("languages/english_2026-04_24l/embeddings/george.safetensors", 23600472, "3ed67d1b6c6bfb06ae1f287b7b2568c8720d370d1111080890827481c966cf70")),
        "mary" => Some(pocket!("languages/english_2026-04_24l/embeddings/mary.safetensors", 23797080, "405183f5d355d956837be312117ce5735244466130a2907b18c3690cce12c327")),
        "jane" => Some(pocket!("languages/english_2026-04_24l/embeddings/jane.safetensors", 29302112, "e6bc848dc1fcd56327d8a9da30eb2918c4de6a3f66ccfb18de147900ea1c7289")),
        "michael" => Some(pocket!("languages/english_2026-04_24l/embeddings/michael.safetensors", 28515680, "ddb4f5a8920e63431c4bdec9976b83b739e3230409bb9149d929699e0c75bd83")),
        "eve" => Some(pocket!("languages/english_2026-04_24l/embeddings/eve.safetensors", 24583512, "519c3f3c6ff238303cb6a5c043be20adae7ee49a137fce899235852ec0851fcc")),
        "bill_boerst" => Some(pocket!("languages/english_2026-04_24l/embeddings/bill_boerst.safetensors", 26156376, "471ce92e36761e2569b2153fd59fce7b6d41107f6d0855db798e0e140e09806e")),
        "peter_yearsley" => Some(pocket!("languages/english_2026-04_24l/embeddings/peter_yearsley.safetensors", 14556464, "a180ede1f60b775cf54279a1806fec5403c6c3cd07cd5ec69b91e40f0987eafc")),
        "stuart_bell" => Some(pocket!("languages/english_2026-04_24l/embeddings/stuart_bell.safetensors", 20258136, "3a692b19aa99f36d49a90d5fdfe8396c685dfb28e48b8a36bffeaaa63fc7631f")),
        "caro_davy" => Some(pocket!("languages/english_2026-04_24l/embeddings/caro_davy.safetensors", 20258136, "15e8f004ccbc17554c1c1b5c7a9ab27daf1bc5e63032247a3052404c14cea25f")),
        "giovanni" => Some(pocket!("languages/english_2026-04_24l/embeddings/giovanni.safetensors", 16522552, "db85d3145cf1791e76bccbbcdc99c02bd8bee0730880f8f26c99545ba1216f7e")),
        "lola" => Some(pocket!("languages/english_2026-04_24l/embeddings/lola.safetensors", 21831000, "c0a4038a775f043508995bda3a6b814504b0abc7c89e38ab121a3f3e36be2586")),
        "juergen" => Some(pocket!("languages/english_2026-04_24l/embeddings/juergen.safetensors", 24386904, "4d1f18d071976162b76666d4ffc8b46c12554fbf21a41ae621dc54422a122387")),
        "rafael" => Some(pocket!("languages/english_2026-04_24l/embeddings/rafael.safetensors", 24976728, "1a2aedf2e93becf669ff0b075d40667a20fc841602a21968c23b7a04d91deb95")),
        "daan" => Some(pocket!("languages/english_2026-04_24l/embeddings/daan.safetensors", 15539512, "3ad7a4dfb92680caacc23234747e3414c00d1ff9da519e8369868c3607deb28d")),
        "estelle" => Some(pocket!("languages/english_2026-04_24l/embeddings/estelle.safetensors", 30285152, "2fe9d0cde0e4ad42f0cfd96392db8f07ed601cd8ca0e866fae8eedfd76ec006b"))
    }
    ENGLISH_2026_01: ("pocket-tts:english_2026-01", "xn", Synth::Pocket("jan"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_2026-01/model.safetensors", 235738732, "58aa704a88faad35f22c34ea1cb55c4c5629de8b8e035c6e4936e2673dc07617")
    ] {
        "alba" => Some(pocket!("languages/english_2026-01/embeddings/alba.safetensors", 6195000, "95434ecb2f4bb409b21e198992f79f13453ba894f1b515ef27bb841b52c702c0")),
        "marius" => Some(pocket!("languages/english_2026-01/embeddings/marius.safetensors", 6195000, "80ab1d51a809798ec0498ba38af09254421b32c5f26a9f58d7bb49b0f885ad5d")),
        "javert" => Some(pocket!("languages/english_2026-01/embeddings/javert.safetensors", 6096696, "dfb109d7523cfe3aa256c00ad74795565f7c32dc40859544fb1356d6347dc1ce")),
        "jean" => Some(pocket!("languages/english_2026-01/embeddings/jean.safetensors", 6047544, "56a52968328c154a074356c40553719c7fcc68d23aaad168ea1b942093a359d2")),
        "fantine" => Some(pocket!("languages/english_2026-01/embeddings/fantine.safetensors", 6391608, "68eba9ff037e30569147bee349bed91e97966091b5c43bfbb7cb3932a5d7cd40")),
        "cosette" => Some(pocket!("languages/english_2026-01/embeddings/cosette.safetensors", 6195000, "0380fc886e474ff48847b5ca0f4e2bc802a5ea2bd2bb7f2299801b68e8e1a855")),
        "eponine" => Some(pocket!("languages/english_2026-01/embeddings/eponine.safetensors", 6883128, "5c94f465840cf8f6445e7cad7d547f254cb3fb099763a72c316d9a2cf7cf529d")),
        "azelma" => Some(pocket!("languages/english_2026-01/embeddings/azelma.safetensors", 7128888, "1128916952fb3d17eacfa46c8974423a4424990b455559667ad9a8db508b55d4")),
        "anna" => Some(pocket!("languages/english_2026-01/embeddings/anna.safetensors", 7571256, "9361a29109536c9b8967550516578c165c42057e0a0156e6e8103ee4b63bf236")),
        "vera" => Some(pocket!("languages/english_2026-01/embeddings/vera.safetensors", 6637368, "0b0cfe44eeefe4db333cd6df025891b9bfd328dc210e01fa46bea14194964ddb")),
        "charles" => Some(pocket!("languages/english_2026-01/embeddings/charles.safetensors", 6145848, "4725fc6a04e9951fd7d32fa20773cef397bf11a0fc448f56a37b4467bd8bb603")),
        "paul" => Some(pocket!("languages/english_2026-01/embeddings/paul.safetensors", 6784824, "e1775cc7ec8655824c8a064dd245d76bdacd8afc6fa11db5ae74d42a03989542")),
        "george" => Some(pocket!("languages/english_2026-01/embeddings/george.safetensors", 5850936, "2ad4faea89e395aac9e832353968ea20d3f77dad3c3fc403b18e801f8baba130")),
        "mary" => Some(pocket!("languages/english_2026-01/embeddings/mary.safetensors", 5900088, "a2b7990900160efc65714f1987436a7fd5b07f01a2f2967467b3be1edf7dc121")),
        "jane" => Some(pocket!("languages/english_2026-01/embeddings/jane.safetensors", 7276344, "631052bb421e2c7fbb0ff12cb375c1547519a233a1a75f0dd060b77f25f13188")),
        "michael" => Some(pocket!("languages/english_2026-01/embeddings/michael.safetensors", 7079736, "1cedf60e4af87951389bfdb518a984a73eff4deb433504e31f121b08193743a5")),
        "eve" => Some(pocket!("languages/english_2026-01/embeddings/eve.safetensors", 6096696, "3ae08ad0ffcf883ec26801df0ff20f3396ebb034b305f14c79c43ed41b70b90f")),
        "bill_boerst" => Some(pocket!("languages/english_2026-01/embeddings/bill_boerst.safetensors", 6489912, "d52c397b90bd5af80425ddb50be1b0bdc80aa8faa8963d9b1a0e85e7a9cd6796")),
        "peter_yearsley" => Some(pocket!("languages/english_2026-01/embeddings/peter_yearsley.safetensors", 3589936, "61b95f092cf11e618a03a1d97e21dd9ab08f01fdfdeb82f53be10b7ad1571d08")),
        "stuart_bell" => Some(pocket!("languages/english_2026-01/embeddings/stuart_bell.safetensors", 5015352, "e11651c9950ff7fc055b5117abff2ea7af4c6066b7e2fc38f3a2759254da1079")),
        "caro_davy" => Some(pocket!("languages/english_2026-01/embeddings/caro_davy.safetensors", 5015352, "941207a81bc2c2af9286917ad5a6018ef27c35f6dc20859ca981fccbdb765bdc")),
        "giovanni" => Some(pocket!("languages/english_2026-01/embeddings/giovanni.safetensors", 4081456, "2bdb1d328b1e910c859fa0a5d53f7f11dd00a7ab0e8cdfdc01c4d9af8f4dc06a")),
        "lola" => Some(pocket!("languages/english_2026-01/embeddings/lola.safetensors", 5408568, "2e814f56d65d0df18c321e155f9e076c2758537145a3397e90ee677a3597d946")),
        "juergen" => Some(pocket!("languages/english_2026-01/embeddings/juergen.safetensors", 6047544, "fd22f8633693a4939b6a8f4355fe7f10f237764f4ebca205d1f19859d244082c")),
        "rafael" => Some(pocket!("languages/english_2026-01/embeddings/rafael.safetensors", 6195000, "084d2e56ba1c009bac8238dd2f88ffdd8a0143f310e8467eff9d5193675431c6")),
        "daan" => Some(pocket!("languages/english_2026-01/embeddings/daan.safetensors", 3835696, "65bdfa22b4241510a55a87707525d0945922e98b2eceb3285df1adc2bd1c766f")),
        "estelle" => Some(pocket!("languages/english_2026-01/embeddings/estelle.safetensors", 7522104, "80f214b74ba0bbfaeb79d5426d855ed2516287e8c573023f19c648cabde69583"))
    }
    ENGLISH_18M_2026_10: ("pocket-tts:english_18m_2026-10", "xn", Synth::Pocket("18m"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_18m_2026-10/model.safetensors", 111728528, "599329dcea2f2a8d17b575e1c6e11b78822453c9073040d55c26faadf4883188")
    ] {
        "alba" => Some(pocket!("languages/english_18m_2026-10/embeddings/alba.safetensors", 4163992, "11554cbe9f3d3a3e10722932df9952bb44928e534f7af3200524659166b5627a")),
        "marius" => Some(pocket!("languages/english_18m_2026-10/embeddings/marius.safetensors", 4163992, "1af5d5c612ba4229871c3132eabc91566d0aad618b202059abc734cdbc124cd7")),
        "javert" => Some(pocket!("languages/english_18m_2026-10/embeddings/javert.safetensors", 4098456, "f93fa41fccc890a84ea6a2222cdaed5ce7cb6fea75dec1298cf12a65810479b0")),
        "jean" => Some(pocket!("languages/english_18m_2026-10/embeddings/jean.safetensors", 4065688, "c66eec40caef9cccb1c9665fc9475af1137cf35bbd4d7be487ace2141dd8c3f8")),
        "fantine" => Some(pocket!("languages/english_18m_2026-10/embeddings/fantine.safetensors", 4295064, "8d696e34736e9405659307543f510433a82482bfe81cca11a4f55b4f2427b791")),
        "cosette" => Some(pocket!("languages/english_18m_2026-10/embeddings/cosette.safetensors", 4163992, "55ee4a23179f2efde2c4364487597050769b778363fd9dce107772371ed4fc72")),
        "eponine" => Some(pocket!("languages/english_18m_2026-10/embeddings/eponine.safetensors", 4622744, "dd41dac481a1a698a932decb3b809634cd8fba3f6446c30436e9d0eefc0a7145")),
        "azelma" => Some(pocket!("languages/english_18m_2026-10/embeddings/azelma.safetensors", 4786584, "5e9c5834a22bb9ac7f87e57115a7490c7ddb52fdeb38b69613e63d950a2e3892")),
        "anna" => Some(pocket!("languages/english_18m_2026-10/embeddings/anna.safetensors", 5081496, "d4c2f3660183b58d6fedd428ad59ba07ff4ea9f26a16295aba127e281c746450")),
        "vera" => Some(pocket!("languages/english_18m_2026-10/embeddings/vera.safetensors", 4458904, "ff3de83fed9e40fa04f16ecf4b49fa0e535edf7ff4bcb9a4143c4006790af53c")),
        "charles" => Some(pocket!("languages/english_18m_2026-10/embeddings/charles.safetensors", 4131224, "eb78f331b580e06f8389be1250f4f8fea254b86379b2dae9831f86ec5da8b97e")),
        "paul" => Some(pocket!("languages/english_18m_2026-10/embeddings/paul.safetensors", 4557208, "95149168f4665d30debd21bb108d861814836683d78f2b59d0279b7be9e61302")),
        "george" => Some(pocket!("languages/english_18m_2026-10/embeddings/george.safetensors", 3934616, "7e9576e4f99a88277c624a8eb10132eda43599861821dd65952779fb47c6c152")),
        "mary" => Some(pocket!("languages/english_18m_2026-10/embeddings/mary.safetensors", 3967384, "6b4346c5614e2f3702492fb0791272941fa3845e89a32caabdde27810a010f57")),
        "jane" => Some(pocket!("languages/english_18m_2026-10/embeddings/jane.safetensors", 4884888, "5893d033a611f18b3b12fd6deb199532373e136244c92d993da0d26c61fce4ca")),
        "michael" => Some(pocket!("languages/english_18m_2026-10/embeddings/michael.safetensors", 4753816, "627bab18bea38ae88ef20759a70326aaa43f13d6d6c38750bfd22f5e7db4246f")),
        "eve" => Some(pocket!("languages/english_18m_2026-10/embeddings/eve.safetensors", 4098456, "2c586e8153137a129dd79d9e4405bb7fc98a499f7026dcb60f7fa59d27a082d3")),
        "bill_boerst" => Some(pocket!("languages/english_18m_2026-10/embeddings/bill_boerst.safetensors", 4360600, "927a31d7627daf996efce71ee7898a799a9386738077c3bd401bd1445f6f6657")),
        "peter_yearsley" => Some(pocket!("languages/english_18m_2026-10/embeddings/peter_yearsley.safetensors", 2427280, "d1fefbfb347d1917bd3538a14b0937593c44f547540938f0ebf88969768ac199")),
        "stuart_bell" => Some(pocket!("languages/english_18m_2026-10/embeddings/stuart_bell.safetensors", 3377560, "20cac3d2e6233b0c9b1b22278620ecb4752b516bb63feb80400fae59f9d5312d")),
        "caro_davy" => Some(pocket!("languages/english_18m_2026-10/embeddings/caro_davy.safetensors", 3377560, "8af057128e10c559e34a0f7f0b3c30daa31ecc8b2b84613b0416356b4af920d0")),
        "giovanni" => Some(pocket!("languages/english_18m_2026-10/embeddings/giovanni.safetensors", 2754960, "625f17493247f238fd9d5e65650ead3ddc94b45065e1e393b0d45da9dc9c36a0")),
        "lola" => Some(pocket!("languages/english_18m_2026-10/embeddings/lola.safetensors", 3639704, "c7e3befe0c1ad4d0d7e72906c696e0a81075f89c9a68518c7e5e7e8b08da8c51")),
        "juergen" => Some(pocket!("languages/english_18m_2026-10/embeddings/juergen.safetensors", 4065688, "50e931421299914f0d5a093e849a0e8a493657c972f4d98d9b2e87f4b832ed65")),
        "rafael" => Some(pocket!("languages/english_18m_2026-10/embeddings/rafael.safetensors", 4163992, "4b06bd5a5f009baa89df4c332553efd64600082a87c9eead01c87f250d1d7556")),
        "daan" => Some(pocket!("languages/english_18m_2026-10/embeddings/daan.safetensors", 2591120, "91a1f8bec4f4d99b0299602153d8fcaf125e2fddf2835258aac2326274e9de0d")),
        "estelle" => Some(pocket!("languages/english_18m_2026-10/embeddings/estelle.safetensors", 5048728, "ed0302a7a84a2a6c481aef3233807ef1b25c1fc506615e45d4b23bc7ce5d204c"))
    }
    ENGLISH_18M_REFL_2026_10: ("pocket-tts:english_18m_refl_2026-10", "xn", Synth::Pocket("18m"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_18m_refl_2026-10/model.safetensors", 111728528, "4e7a106c1ac5e3c43226565df57523184e574127c4c30c1ea6aadc4ba5e9bafb")
    ] {
        "alba" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/alba.safetensors", 4163992, "e1aa12e17245952e044853867deef5e77ec4474df119cbeefa4ed2a3d878a7b1")),
        "marius" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/marius.safetensors", 4163992, "ee8d2c4702137c6f90b11faf44dcdac05ee9362efac5d7779e65e4372520198a")),
        "javert" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/javert.safetensors", 4098456, "e630c8e33a3d65debc3508c22850f896797e33781983bd181fd974f687e29fc9")),
        "jean" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/jean.safetensors", 4065688, "4f3248052b5bd37097fb042591e5b3a08726f80530b3f7789f702279f9654901")),
        "fantine" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/fantine.safetensors", 4295064, "b2c90da9e47cb7aed7273831f44b11581e250d3c3c3b8c8d05e534155a485956")),
        "cosette" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/cosette.safetensors", 4163992, "617b26e81cc13a4ac6b5b1f03d576ee8686280860f43b50975a63f6afbaae0b3")),
        "eponine" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/eponine.safetensors", 4622744, "d776562833be3034f0ab74153b56ce636991ac365babb1a92e913f8a46ad69c1")),
        "azelma" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/azelma.safetensors", 4786584, "a09604213a5012ab9ac8fe7ef814b0dccc33aed5670d65c66b218e654ec3d0ff")),
        "anna" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/anna.safetensors", 5081496, "af514d3da4d3a832d69b8651829f40d302bf57bea760d9b026a3a0fb34de1500")),
        "vera" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/vera.safetensors", 4458904, "489c2e9468887b589a7410c15295a2264a3b3c2cf580eb142570daecd71b3043")),
        "charles" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/charles.safetensors", 4131224, "b3e003922d6fe251d9889325f04a2e23b539125b3a9a7830904e5c7c2d0f7c45")),
        "paul" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/paul.safetensors", 4557208, "b08ec463cba51fb60240bd9658f2df7db5b392f9cce1bdb4d8a0d2ba2bcbdb70")),
        "george" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/george.safetensors", 3934616, "102ea96092969077f2af9eee37819643fbdb6d7f7ab6682b8bd91bee2499a34a")),
        "mary" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/mary.safetensors", 3967384, "ec6925fdb79fca259a97067e5ed528eb0f1969e7a468ac7ac3f6107e3eee23c6")),
        "jane" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/jane.safetensors", 4884888, "796f7860a0a2a0ca0b57fda2c7fa7a4cb1e5cd77517ced8c35177b5686f15af3")),
        "michael" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/michael.safetensors", 4753816, "0c2ce79817211a343f784db121570e66e658f146eabc4ccd68fcdbb01b4556e3")),
        "eve" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/eve.safetensors", 4098456, "c8d4c47190b0a8f9e9d7053fca237b57ce8dfcacf296faff80d1aaf434ed21ae")),
        "bill_boerst" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/bill_boerst.safetensors", 4360600, "ed422b83f38609b61808093e6a052cb8733a0ab8d63cdc719b9809217ceac019")),
        "peter_yearsley" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/peter_yearsley.safetensors", 2427280, "d5c8d8499a94fb2e6b4789fd23bf20432ff9a397ceaa61f3644ec2868ffae4dd")),
        "stuart_bell" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/stuart_bell.safetensors", 3377560, "55959221c13ea9195e10e7e40c53a916ca6187c776526b2bb3ea9685f5fa93f0")),
        "caro_davy" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/caro_davy.safetensors", 3377560, "c6407c741371506f63b4032f497d7fb7e2a7c73c48102cd29f6fe9b4506194d7")),
        "giovanni" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/giovanni.safetensors", 2754960, "44899655e7b42e1c4e7fbee0bda2bace5df45bc4ce3e9c6585a68a4a42c3dbed")),
        "lola" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/lola.safetensors", 3639704, "27d80b2796c8d7c20aa34354513ca1804b1b12d07e9c674deb82176f4882fe8f")),
        "juergen" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/juergen.safetensors", 4065688, "a1582272bc8f5651e433ee497e54fb41c0fc3b4780e83ff300fdc8d02f13a750")),
        "rafael" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/rafael.safetensors", 4163992, "fa7d5a506401943eb6e514c82e3844b939f6e9689005064ed1615d6d2144cda5")),
        "daan" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/daan.safetensors", 2591120, "126c19418a85a8f3c848e23519a255ffda87ecd8e8bd997456cb8cee1db30aa9")),
        "estelle" => Some(pocket!("languages/english_18m_refl_2026-10/embeddings/estelle.safetensors", 5048728, "f7cb0a771f0487a3350a3a7d40359e3ac9f183e23871f9eb71a411aa3520f37e"))
    }
    ENGLISH_7M_2026_10: ("pocket-tts:english_7m_2026-10", "xn", Synth::Pocket("7m"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_7m_2026-10/model.safetensors", 66482920, "aea704a2989277c1a700abc16fb1442cb6baa2fa9ad32251ef7a5f91e4eb7d58")
    ] {
        "alba" => Some(pocket!("languages/english_7m_2026-10/embeddings/alba.safetensors", 1042832, "fef27ae7a34132e88c81090316145671362da386ab4e5c6b048e5d16800d746b")),
        "marius" => Some(pocket!("languages/english_7m_2026-10/embeddings/marius.safetensors", 1042832, "659cacbfcd15cb49a3ccdb0d32b5f9507e370671ff95f3c172e255906cd8af88")),
        "javert" => Some(pocket!("languages/english_7m_2026-10/embeddings/javert.safetensors", 1026448, "754595549bddb746c2156ce3ff769948233b80f0f484846c1a59bee399245193")),
        "jean" => Some(pocket!("languages/english_7m_2026-10/embeddings/jean.safetensors", 1018256, "2e74ce1d293135343e246897028113d4d923dbe4a993c499f257acb04cb13966")),
        "fantine" => Some(pocket!("languages/english_7m_2026-10/embeddings/fantine.safetensors", 1075600, "37c249b74090687fb7285a8290f292b62efdb56838b7751351442894f68f6315")),
        "cosette" => Some(pocket!("languages/english_7m_2026-10/embeddings/cosette.safetensors", 1042832, "5be9abe4b24cf8ca503b8488b53b5cf0c43e1ca4f8ceba3bcd228cebc7fe9eaf")),
        "eponine" => Some(pocket!("languages/english_7m_2026-10/embeddings/eponine.safetensors", 1157520, "6f5fd9b2bc31ba61561461c0dcb8e4cd5402f0cc93f694d67556986a05b5299b")),
        "azelma" => Some(pocket!("languages/english_7m_2026-10/embeddings/azelma.safetensors", 1198480, "849586a1f3429e73a57b196c2e184518bade6b826a1776e80bd2b28ee0c8c766")),
        "anna" => Some(pocket!("languages/english_7m_2026-10/embeddings/anna.safetensors", 1272208, "7d76ede64b5a1bd0f72523f1c621e86019bb43fa92101a076ed90d6aa1a980ba")),
        "vera" => Some(pocket!("languages/english_7m_2026-10/embeddings/vera.safetensors", 1116560, "e5aac6680ba78e8390ebc7863342591c83c022fec3d6a173268d4c575d68193f")),
        "charles" => Some(pocket!("languages/english_7m_2026-10/embeddings/charles.safetensors", 1034640, "0f2fc6dea26685dbbbf5593c74bbd14ba3f66a32cd1e70ab8c2a6d4aa4e9b697")),
        "paul" => Some(pocket!("languages/english_7m_2026-10/embeddings/paul.safetensors", 1141136, "63e78e5e487381968349d5e74c612482ccce49785d403f9ea5799cef7a0fdf3d")),
        "george" => Some(pocket!("languages/english_7m_2026-10/embeddings/george.safetensors", 985488, "f9b2c15b43e91233c6526a737d59dc0468e7c4cb8d292915f6fd2d98e0f94c1c")),
        "mary" => Some(pocket!("languages/english_7m_2026-10/embeddings/mary.safetensors", 993680, "397cefb8c065e50b4c83ba3c9dbac3f52782c29e7ee5a0406190da9b3a6b42eb")),
        "jane" => Some(pocket!("languages/english_7m_2026-10/embeddings/jane.safetensors", 1223056, "dd91d02e5362e902a5789c82abe6a0203a9e47aefb29c8497b1d19b7dd48a14e")),
        "michael" => Some(pocket!("languages/english_7m_2026-10/embeddings/michael.safetensors", 1190288, "db16706731c51cb3cd4b31ddc7bfe1809e078c1f235659a77c6dfbf3c60da92d")),
        "eve" => Some(pocket!("languages/english_7m_2026-10/embeddings/eve.safetensors", 1026448, "9098d0039702bf2020e0cf425a56508d95fa874cda81b7a3eb01093c318d0d7b")),
        "bill_boerst" => Some(pocket!("languages/english_7m_2026-10/embeddings/bill_boerst.safetensors", 1091984, "a050de1080452e84698aaea1e989ac9edcff1d11b4b865530af924bda79dda97")),
        "peter_yearsley" => Some(pocket!("languages/english_7m_2026-10/embeddings/peter_yearsley.safetensors", 608640, "6cca89ab549852c3d111178a6facd9466e2672934e520e0483e7b4880d990eab")),
        "stuart_bell" => Some(pocket!("languages/english_7m_2026-10/embeddings/stuart_bell.safetensors", 846224, "82c2fbaa8ad7c430096f0bafbb4232392dd341fc7674756f82ed34522488fe37")),
        "caro_davy" => Some(pocket!("languages/english_7m_2026-10/embeddings/caro_davy.safetensors", 846224, "67c87b0499a7fcd6cb05cb19cde86089fba8591dba393c7d0c9e7b8962df7c61")),
        "giovanni" => Some(pocket!("languages/english_7m_2026-10/embeddings/giovanni.safetensors", 690560, "574c233d090970f9f98856c4e3566c17a7860d0368b4183ff212f348d3844036")),
        "lola" => Some(pocket!("languages/english_7m_2026-10/embeddings/lola.safetensors", 911760, "5863b5528a869ecfcc29032dcf05d40e81177c8f455257b0afb331b127f59387")),
        "juergen" => Some(pocket!("languages/english_7m_2026-10/embeddings/juergen.safetensors", 1018256, "76e935bbe30deb417c45405d79169f08187d3dc54640396562ed6e2c3f79e892")),
        "rafael" => Some(pocket!("languages/english_7m_2026-10/embeddings/rafael.safetensors", 1042832, "e5b627b84e24abf5727da4ef7e75bb23a3f75fcaa9f69f513eb61340830f2568")),
        "daan" => Some(pocket!("languages/english_7m_2026-10/embeddings/daan.safetensors", 649600, "338b5b86cba6c7952c82d333816affc3c33ada79f11d6a73a5bbedc0e5fee83f")),
        "estelle" => Some(pocket!("languages/english_7m_2026-10/embeddings/estelle.safetensors", 1264016, "2fcc340d6e9a071777200c1fa449cd1ab0fbe31a65fbc9073f3b79a0538903a8"))
    }
    ENGLISH_7M_REFL_2026_10: ("pocket-tts:english_7m_refl_2026-10", "xn", Synth::Pocket("7m"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_7m_refl_2026-10/model.safetensors", 66482920, "30df0cd7bf42c0ec0ad40dd33869ed6dfef0a16318ac585f29d95b45d3287dd3")
    ] {
        "alba" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/alba.safetensors", 1042832, "2132e156c08f57779a694bb4b57174b1dd8dd1ccb414e8d8df090a648fac13cd")),
        "marius" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/marius.safetensors", 1042832, "35643411989ab84e5b51c2077c9e87074371dac23fd36dee1640ce634f34b9ab")),
        "javert" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/javert.safetensors", 1026448, "4819611da29c7a52d53f80676fa3f16bd7e6fe40ec733805fe19acbb4ef291e9")),
        "jean" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/jean.safetensors", 1018256, "61fe19f66ca277631300b33095aa4c1a9c1061a49d78486fee1ffe6e8731b899")),
        "fantine" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/fantine.safetensors", 1075600, "7f33e6c7e7850c2d80e3a3858067ff3870c08153a08989959d0619c47aae36f9")),
        "cosette" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/cosette.safetensors", 1042832, "ea862cdc711b3aea9b2f04fdc03f220202dc738ba4182dd70195b7c8d70d77ca")),
        "eponine" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/eponine.safetensors", 1157520, "2db775e5ce9f461354ad8631e6ecffbc1e2b589709c4040408b3a41c697d41b0")),
        "azelma" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/azelma.safetensors", 1198480, "deeccba23fa39754cd313027105c189f19d73694203c032850bb689a1f87016d")),
        "anna" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/anna.safetensors", 1272208, "c40b88617a3bbe2d015643c4e6012d99bf4dc9702e395c3b056c756c8ddff116")),
        "vera" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/vera.safetensors", 1116560, "253a978406d8bb1a346037c170757631a740c696931bcb22b99c8288ae1a8224")),
        "charles" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/charles.safetensors", 1034640, "4215a2425690ae0b1f1800beb65f359d3970f7fd0067318d5792237f78e9b90b")),
        "paul" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/paul.safetensors", 1141136, "6fee29d8b7dd6b4e15a2eb5028237b9b5e948957b34d010c44a984afb185c0b4")),
        "george" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/george.safetensors", 985488, "b3bde9be32b74189b44042c172dcfb0bb821433d1d53e181319ff5cf3ebcb681")),
        "mary" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/mary.safetensors", 993680, "2b84c624e4aa58d38870b61318b040bde154abfcca2fe1391fc95a5cd46e45dd")),
        "jane" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/jane.safetensors", 1223056, "9e89881aa46f05efa038f9bb3a46bdb89ce580dc1d079acdbe44ba0b5ce4eca7")),
        "michael" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/michael.safetensors", 1190288, "8617cd74d7f90f46d6e6566d8a2929f47a0b204826959977eb2c65c147edce2e")),
        "eve" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/eve.safetensors", 1026448, "ac9e3587cc8522cbeef6607b1c9f2328701cde701e4049abfca49610c7e7bd80")),
        "bill_boerst" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/bill_boerst.safetensors", 1091984, "3327b81bc5a27968c8165862a2d80aa10480d0739d4dee6aa1c9bdb93cc53dc1")),
        "peter_yearsley" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/peter_yearsley.safetensors", 608640, "501ca8754a2c1a109c2dcfeb939f50bfb011117e49d09e4ecc5b22eef4319c46")),
        "stuart_bell" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/stuart_bell.safetensors", 846224, "82f3ab605a987ec06742d6d214e4df6e5f0b385929ad297deeda8ddf2bce5f9a")),
        "caro_davy" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/caro_davy.safetensors", 846224, "aff203960cece9a9a79a8cc665eee82eb933e1ad95a3a07010a43240c45db4c5")),
        "giovanni" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/giovanni.safetensors", 690560, "cc77c760f85526f1a9b13f4c12c0490740231751d49a560cfc9fb664631fd457")),
        "lola" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/lola.safetensors", 911760, "586ba49d2601edd02fb43f930319b090fe92f5072418e4581689c32530e8fbf4")),
        "juergen" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/juergen.safetensors", 1018256, "72069e5dcebab0f7944628d2d750c52328e4b96627c435880c48ae6dd1c6f1cb")),
        "rafael" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/rafael.safetensors", 1042832, "a149ab35715a6d98bb96e993af1c2d6d6789c6315d2faea393a6b40134b12a7b")),
        "daan" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/daan.safetensors", 649600, "f2ab7d9e36b34bcfc709d7e6b3af3b93a6d498b87d361188f4cb67759fa539a0")),
        "estelle" => Some(pocket!("languages/english_7m_refl_2026-10/embeddings/estelle.safetensors", 1264016, "8e23bfc5e0297330e64195d94ee443b7964cd782db042a8be52a908e50d9c704"))
    }
    ENGLISH_2M_2026_10: ("pocket-tts:english_2m_2026-10", "xn", Synth::Pocket("2m"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_2m_2026-10/model.safetensors", 46713080, "74b5fcec78f552580d54010029275beff2e2767596b780dcd3bc022beacfcc8c")
    ] {
        "alba" => Some(pocket!("languages/english_2m_2026-10/embeddings/alba.safetensors", 522632, "3f561ebfdb6670e89b441bcdf35b3e86e25a620dfaa4eaf5637a63833d367b7c")),
        "marius" => Some(pocket!("languages/english_2m_2026-10/embeddings/marius.safetensors", 522632, "12953c57b394597c027daf792bcb2c04ca1e6f35675f3920da8b8878ea089b57")),
        "javert" => Some(pocket!("languages/english_2m_2026-10/embeddings/javert.safetensors", 514440, "966dade62e74509db5a13f50cc9c64025ea5c2b412bbd1a75db9c760346d5212")),
        "jean" => Some(pocket!("languages/english_2m_2026-10/embeddings/jean.safetensors", 510344, "6c3920f57656862c61cc25ea38413be51fdb58e62e67579fbb87df499da7772b")),
        "fantine" => Some(pocket!("languages/english_2m_2026-10/embeddings/fantine.safetensors", 539016, "56436f3f12dd63054d94b3cbf4eebcca828c56467e1354d570551f67d9f8b1d4")),
        "cosette" => Some(pocket!("languages/english_2m_2026-10/embeddings/cosette.safetensors", 522632, "ce2ade8ba4923e6d4f3ffb532e391eb6ab44a4d3ae5caaa88fcef19c075fb285")),
        "eponine" => Some(pocket!("languages/english_2m_2026-10/embeddings/eponine.safetensors", 579976, "19f2e11d4b308567b5c1e4663e08f22bb211dbcb851cbf88335faa0b7d743dad")),
        "azelma" => Some(pocket!("languages/english_2m_2026-10/embeddings/azelma.safetensors", 600456, "6cbf48a684b90850a33460a23949e03edf58185b6286eb12e388116032a5c0d1")),
        "anna" => Some(pocket!("languages/english_2m_2026-10/embeddings/anna.safetensors", 637320, "577dbc7a2fee7f62d776476505525bb50ad2f26c8f9dde98bcaaa92a1e33c540")),
        "vera" => Some(pocket!("languages/english_2m_2026-10/embeddings/vera.safetensors", 559496, "f6c8448d5816c700f5a78e2d094b44c573fb1b0f8ea98509972fbb8511d45414")),
        "charles" => Some(pocket!("languages/english_2m_2026-10/embeddings/charles.safetensors", 518536, "212f16f275ea80bbcfdd4a7ad8cc09bd91ef42ecbae95d02058f5f62a5d1083d")),
        "paul" => Some(pocket!("languages/english_2m_2026-10/embeddings/paul.safetensors", 571784, "0492252a235a25b7b4e4eb1247e3592797ed54c88538db6351c9542cffbc01b7")),
        "george" => Some(pocket!("languages/english_2m_2026-10/embeddings/george.safetensors", 493960, "3b6da9fa25692b25b03ab65f9b551a066928fcccb096f9eef5d22f72e24e027f")),
        "mary" => Some(pocket!("languages/english_2m_2026-10/embeddings/mary.safetensors", 498056, "77b0a94e7bd5e1208b0234abbbd963fac14988e6e1d6a8b1d45f42b1ed0ff48e")),
        "jane" => Some(pocket!("languages/english_2m_2026-10/embeddings/jane.safetensors", 612744, "f6f98e6a1c1b01fab3a16016c9e1101bcab00a8b0695b87aead5d95a0bd1b639")),
        "michael" => Some(pocket!("languages/english_2m_2026-10/embeddings/michael.safetensors", 596360, "25a743b24177f77fbfdd200b739255bb7dbaddabf1aa800d06aed16084d0e9d3")),
        "eve" => Some(pocket!("languages/english_2m_2026-10/embeddings/eve.safetensors", 514440, "d253bd709bed34da50593ad0cfe708057f76b8e034a1e930814664dc29aeae93")),
        "bill_boerst" => Some(pocket!("languages/english_2m_2026-10/embeddings/bill_boerst.safetensors", 547208, "2ab7af45cf8e787ac8901d32bcc398c032fadce9e880a55ebba8f2f326eb1a61")),
        "peter_yearsley" => Some(pocket!("languages/english_2m_2026-10/embeddings/peter_yearsley.safetensors", 305536, "eacc7971450576c98733d01a24efa9463d8b1c43ea40c6d34e0f71224242a542")),
        "stuart_bell" => Some(pocket!("languages/english_2m_2026-10/embeddings/stuart_bell.safetensors", 424328, "867587bf7ba7d2dd77eceb92f83fec7413a1b94702fbd061b1cd40b2ea020094")),
        "caro_davy" => Some(pocket!("languages/english_2m_2026-10/embeddings/caro_davy.safetensors", 424328, "061f34174ea7ef53bcd766a3b0b6811a381ab275d05780a36c12e52aa3631af2")),
        "giovanni" => Some(pocket!("languages/english_2m_2026-10/embeddings/giovanni.safetensors", 346496, "9547e3c8e20f09129628f57b9eb391c7faa31d682684914f3b3d6a2a584e854c")),
        "lola" => Some(pocket!("languages/english_2m_2026-10/embeddings/lola.safetensors", 457096, "37f306d128926488c438dc1e0abd830b4b3b00e5edec1c42d29702c10917e5c0")),
        "juergen" => Some(pocket!("languages/english_2m_2026-10/embeddings/juergen.safetensors", 510344, "a8adaf40f9e6eb5233d18c4b1bb97c95daecf3a94403f3f9a54bcaa7e2203bf3")),
        "rafael" => Some(pocket!("languages/english_2m_2026-10/embeddings/rafael.safetensors", 522632, "ca4d6d1e5c3069ad054f4455ab60db220629239aabfbe79c8ea76b3373592914")),
        "daan" => Some(pocket!("languages/english_2m_2026-10/embeddings/daan.safetensors", 326016, "5dc781208c7b974a17b4cd9134ef1d844ad78ce855d5c09aca8be3cbb8d13328")),
        "estelle" => Some(pocket!("languages/english_2m_2026-10/embeddings/estelle.safetensors", 633224, "af08624e81b5ed16c449ccc1792e8c00ad3ed4bffe905a841c20cc29bb38e0f1"))
    }
    ENGLISH_2M_REFL_2026_10: ("pocket-tts:english_2m_refl_2026-10", "xn", Synth::Pocket("2m"), &["en"], 1) [
        tokenizer!("languages/english_2026-09/tokenizer.json", 245020, "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687"),
        pocket!("languages/english_2m_refl_2026-10/model.safetensors", 46713080, "9f6ef36a61a2f1a6ccc51d20eb7cd2bdcbeb1f8fe33a8c3fceef630116993303")
    ] {
        "alba" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/alba.safetensors", 522632, "ac4d7735dc6b5d0591400660a23e9eace974aa1f4085a5be4a8ea2ddfc4ecce8")),
        "marius" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/marius.safetensors", 522632, "ce1ee88afe95e2770fdd357a982376df590ee5392c5e6f3edfd6593fc59caf5b")),
        "javert" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/javert.safetensors", 514440, "c4cc157fb22ac1d02aeadaeceb268faf2a96aec8a8ce1fea7a770676f246d4e7")),
        "jean" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/jean.safetensors", 510344, "551418036f861359ebf32547c5c1c96c5641e7d386eab10308662d8e83d1a824")),
        "fantine" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/fantine.safetensors", 539016, "e7eff3844cc60184b1c8d08ff7584372f1c1d8425acbbc4ebd423b331794ca53")),
        "cosette" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/cosette.safetensors", 522632, "a0d92c9118424cfd5054a50d32a304e75b6cb1250eb4810163b167a3dbb69862")),
        "eponine" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/eponine.safetensors", 579976, "59660f66ad992a7587e18e910da2cd88721c37cfa8c3d73eae46526ff20a14ef")),
        "azelma" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/azelma.safetensors", 600456, "2763c86fe750e2107f65ae84c1bc4b9e2b55a33551af6dde5034747146231564")),
        "anna" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/anna.safetensors", 637320, "f80bda606f373923592002af0f6e7e99b9292d4a92c46f2d0c96197f066da957")),
        "vera" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/vera.safetensors", 559496, "58a979e1813aaa660ae9e896acb1491d9577304adfacba465829de1e1b83d3ca")),
        "charles" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/charles.safetensors", 518536, "51797596299e1577330ae038e54cea9a0676af494268b048cd1896a752613463")),
        "paul" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/paul.safetensors", 571784, "381b60557f2978d80db276322c48de0e9c832316220abc74dc915cc89361a9e6")),
        "george" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/george.safetensors", 493960, "b2576c7907b460f90db35fce3f34621191668da1b8c524d00150866bb5cabc49")),
        "mary" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/mary.safetensors", 498056, "5e910f7ae626e4ba3e02b6c27c546eecef32cfefd3bbe41151a80ffe0ec52530")),
        "jane" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/jane.safetensors", 612744, "15d192b57241416016975ad0f7b1f8db8805fd2fc0feb586a99f8297ef6286e7")),
        "michael" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/michael.safetensors", 596360, "15a1b4b801e7e93a9374ea9a26aa543dd61441a821a48cb1c2027ab3ebb99e3d")),
        "eve" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/eve.safetensors", 514440, "88297e5abc457af3dc26143503e03b39dc01b201f7a8b4a0112120de02296313")),
        "bill_boerst" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/bill_boerst.safetensors", 547208, "25e9b3c3f2723b856cac1c8f115a2cf66c9bcb8a517456ad0d45dacbb6ffd784")),
        "peter_yearsley" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/peter_yearsley.safetensors", 305536, "097df13d6c93957a2fae6858deefa9c8694fcc4dcdcdaf47869816a6eb22d25a")),
        "stuart_bell" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/stuart_bell.safetensors", 424328, "46649b18669290db636999fe942e54c4ba8ca3fb529eaaeaa2aa8766d0ea5f3c")),
        "caro_davy" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/caro_davy.safetensors", 424328, "80f7091e42d396be23e5fdb15f3852c745ba5e5e770012fd9e22dbc826c1942a")),
        "giovanni" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/giovanni.safetensors", 346496, "30a65aa94d44ea252d16ac691720b369dd909114cfc1cc74b7c81096fc0f4cc8")),
        "lola" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/lola.safetensors", 457096, "eb678f093bb4dd8985ffd91d9646fb234907df0572f272fb413cc1662ad36b85")),
        "juergen" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/juergen.safetensors", 510344, "830c13871117940f8f1320448f051b0464c7c93c57c3a2289dc59d464736b325")),
        "rafael" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/rafael.safetensors", 522632, "2254848bfb9983e5e4823c6ed21b84034b00a382423b1603b3b8c40d167cb755")),
        "daan" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/daan.safetensors", 326016, "620251780cb1058b3cbea853ca387b798a96ac51d8c3167aff81e187bbeff4fa")),
        "estelle" => Some(pocket!("languages/english_2m_refl_2026-10/embeddings/estelle.safetensors", 633224, "32c7fd3bf27933109f8900d97e04dbb7bcf22a0bf066443badfcab1579d8f8a5"))
    }
    DUTCH: ("pocket-tts:dutch", "xn", Synth::Pocket("base"), &["nl"], 1) [
        pocket!("languages/dutch/tokenizer.json", 245206, "e6f610b98c427641b4ab0e1024dca7843e3d6b620871a14b204932e42c5a1736"),
        pocket!("languages/dutch/model.safetensors", 219029196, "59b5c3249ab05e8b5fcb0a296e9b0cb0c0a20da5e1fd28c04bb90b2175612aeb")
    ] {
        "daan" => Some(pocket!("languages/dutch/embeddings/daan.safetensors", 3884848, "be6b053e504c8345a9832c1e3676f539304a2921c416b7140ec5ebb5f95016c4")),
        "alba" => Some(pocket!("languages/dutch/embeddings/alba.safetensors", 6244152, "97382de7d9265cd3cbeb54dab54dd8b3db8e24bc12bdc540ac971be10f5e161a")),
        "marius" => Some(pocket!("languages/dutch/embeddings/marius.safetensors", 6244152, "415745f5dfc458eff2bd9eaffbe334a508e25feb90370a06c5ef65d873aef9af")),
        "javert" => Some(pocket!("languages/dutch/embeddings/javert.safetensors", 6145848, "2bd02cf08f303a2cb42b59eb61c9ef59106b67cec00d317123a329b1c0100f96")),
        "jean" => Some(pocket!("languages/dutch/embeddings/jean.safetensors", 6096696, "eecdb60c5d62b3ed85e9286ecb539ecb95264ee172a9697cc1b685a87e03a301")),
        "fantine" => Some(pocket!("languages/dutch/embeddings/fantine.safetensors", 6440760, "432e93e52dd344c22b8ddc7542976cb1f271b1848d1f1a213eff31081c4bc795")),
        "cosette" => Some(pocket!("languages/dutch/embeddings/cosette.safetensors", 6244152, "79e66e9d1f87fe856a9256c2a38cc525d6877bd494c5bdc746f5479c8fa289f8")),
        "eponine" => Some(pocket!("languages/dutch/embeddings/eponine.safetensors", 6932280, "c676647359421a79929ab7dce87ecfb5a475d1b153aacbe5fd8e7c2b1b7e6375")),
        "azelma" => Some(pocket!("languages/dutch/embeddings/azelma.safetensors", 7178040, "b8a7ef6d1584ca3d0d329c6fc77efeb07c09ae9e51de871db2e98373699b80f9")),
        "anna" => Some(pocket!("languages/dutch/embeddings/anna.safetensors", 7620408, "ed10d118e1f2518b035ba01e8c2ed587cd4e0463c391038a067414f85d530494")),
        "vera" => Some(pocket!("languages/dutch/embeddings/vera.safetensors", 6686520, "b55621ad1fe1b361c199fea23a7f23b1b75b59996251805f6d14f445c2b5f104")),
        "charles" => Some(pocket!("languages/dutch/embeddings/charles.safetensors", 6195000, "d7dfd18871ba1606420ac794b4eabb9d9f8ac6eebe79c4e3445810a4aa7e4248")),
        "paul" => Some(pocket!("languages/dutch/embeddings/paul.safetensors", 6833976, "494c28306fe00a79225a2a7967dc236f734c1f69d2bbe27f4911e55e44c355ee")),
        "george" => Some(pocket!("languages/dutch/embeddings/george.safetensors", 5900088, "b988fd6b951b7dda0dbb08f71ce7f14cb4388854bd38c060a878284f86a3e79a")),
        "mary" => Some(pocket!("languages/dutch/embeddings/mary.safetensors", 5949240, "735421530482aa9376185e2e303af8d50d58595e90f98d0788c0d910f8e60bcd")),
        "jane" => Some(pocket!("languages/dutch/embeddings/jane.safetensors", 7325496, "36816d4767fe69a67eeb4d9778c71eea272f34d99d63c2af8c47cf772339b5c1")),
        "michael" => Some(pocket!("languages/dutch/embeddings/michael.safetensors", 7128888, "4d2c7be46735a8c0d56b2995df4a25edd5185a0e678dc9ddd27ac0cff66e4b80")),
        "eve" => Some(pocket!("languages/dutch/embeddings/eve.safetensors", 6145848, "62ee832066e869fa890baa300270b3dcdd2d21e0e3aeba7da9335a3f61d0d7c9")),
        "bill_boerst" => Some(pocket!("languages/dutch/embeddings/bill_boerst.safetensors", 6539064, "3ba8d3197deab64a1be4753aff4b55ba7032fa053ca7238ecdf962c6caa1dacf")),
        "peter_yearsley" => Some(pocket!("languages/dutch/embeddings/peter_yearsley.safetensors", 3639088, "6f6d99b59d97a37e6ad6591f09d80e358519f9a8b0c7507d419bde4aa93eaac9")),
        "stuart_bell" => Some(pocket!("languages/dutch/embeddings/stuart_bell.safetensors", 5064504, "2245b79ca7242a055ef42c9772efe6619fa6a0086812233279f903b0b2a4cb3c")),
        "caro_davy" => Some(pocket!("languages/dutch/embeddings/caro_davy.safetensors", 5064504, "4d7adabad1d66687c1dc59df2de36786da76827511941a4726a0219f6c2d11de")),
        "giovanni" => Some(pocket!("languages/dutch/embeddings/giovanni.safetensors", 4130608, "35e65bbb455b97e0d1e969bce58918cf23983095ddaf9c7a09d6f8db2d7dfbaa")),
        "lola" => Some(pocket!("languages/dutch/embeddings/lola.safetensors", 5457720, "51f636257ed49587590608426cd77c91eef2bbbfa2c622d80c91291ecb8f376c")),
        "juergen" => Some(pocket!("languages/dutch/embeddings/juergen.safetensors", 6096696, "046922b8ff4af1dbced25672472b96dfad8539886b599f2a46189c8bbc75eec3")),
        "rafael" => Some(pocket!("languages/dutch/embeddings/rafael.safetensors", 6244152, "f50bdd0dff7aa76e09b8d2f9a3229c76c3e6562fb53a9f59482780e7d8a38b79")),
        "estelle" => Some(pocket!("languages/dutch/embeddings/estelle.safetensors", 7571256, "c2f8d01e4b710d45b5c9da236d72540e1890c59ff09f0ac8907af6a43b2c28b3"))
    }
    DUTCH_24L: ("pocket-tts:dutch_24l", "xn", Synth::Pocket("deep"), &["nl"], 3) [
        pocket!("languages/dutch/tokenizer.json", 245206, "e6f610b98c427641b4ab0e1024dca7843e3d6b620871a14b204932e42c5a1736"),
        pocket!("languages/dutch_24l/model.safetensors", 672178676, "c1b01fcf28b0a20411db2516ec17f26638444ee078cd9759818417debd473828")
    ] {
        "daan" => Some(pocket!("languages/dutch_24l/embeddings/daan.safetensors", 15539512, "1502bb974230c33fbaa3cd0188f7654a227eed02638acc18395bc5522b749274")),
        "alba" => Some(pocket!("languages/dutch_24l/embeddings/alba.safetensors", 24976728, "d15b0604df5b796552f281cbf7429f43bb23b6db52aaa218706165b5d79c39b0")),
        "marius" => Some(pocket!("languages/dutch_24l/embeddings/marius.safetensors", 24976728, "03ae7faafa89486baf13e96be858384b3bf25fe6d38ff37e5a5c4cf528970485")),
        "javert" => Some(pocket!("languages/dutch_24l/embeddings/javert.safetensors", 24583512, "8aef9610ea788ff1bcad6598086d17ce642bf20d2fbcbea600f672fd432537af")),
        "jean" => Some(pocket!("languages/dutch_24l/embeddings/jean.safetensors", 24386904, "c42cf5b693addf899a51fee393560f8ddc4eb1e0536fbd7d85953d5abe54ebee")),
        "fantine" => Some(pocket!("languages/dutch_24l/embeddings/fantine.safetensors", 25763160, "82b51cc403c289199cfe45e07ce9abe9a1e24844e61852fb7465d8249ab2a271")),
        "cosette" => Some(pocket!("languages/dutch_24l/embeddings/cosette.safetensors", 24976728, "b43c4f1ec4e54384d41b1646ad3b8e3e8003a08892e63543db9e826c1bc6fa0d")),
        "eponine" => Some(pocket!("languages/dutch_24l/embeddings/eponine.safetensors", 27729248, "ba6f4b59be94a503fb9db08201e2c9cebf88d270a38c6b17a5ebbaaea439bad2")),
        "azelma" => Some(pocket!("languages/dutch_24l/embeddings/azelma.safetensors", 28712288, "8dc4e69b7cc23d18d39cc15f4375f1d4a5de329d9c7c4d3563a8aa55210a7edb")),
        "anna" => Some(pocket!("languages/dutch_24l/embeddings/anna.safetensors", 30481760, "43e2b2834d0d0d4ed1970396ddb0bcaf0fa886ea7c5cd19663f83ae200285672")),
        "vera" => Some(pocket!("languages/dutch_24l/embeddings/vera.safetensors", 26746208, "6e67731b67a27171ea9373f1548558385422005f02a76e8b21930701053c1718")),
        "charles" => Some(pocket!("languages/dutch_24l/embeddings/charles.safetensors", 24780120, "b7ae74bcd9e6383707c82fb3dae4a8a6a35dc425ef1cd06f03130523ba621343")),
        "paul" => Some(pocket!("languages/dutch_24l/embeddings/paul.safetensors", 27336032, "7aebe943d04f2fb3e402b301a3abcc43360b79d4b6da4d5278dd2fb75fd4941e")),
        "george" => Some(pocket!("languages/dutch_24l/embeddings/george.safetensors", 23600472, "b4e75a818fc6e4dfdf1b779e3db5cf3fb1fcae96072eb7ee4b626041cd2bea24")),
        "mary" => Some(pocket!("languages/dutch_24l/embeddings/mary.safetensors", 23797080, "0327b1b5b91288877fa391f4bd8154878bec39a45419419c1a181ad04ffa85b6")),
        "jane" => Some(pocket!("languages/dutch_24l/embeddings/jane.safetensors", 29302112, "d2d0bc912024449981250e2a069437d633c81b6eb772ec2b740dbf99f62239dc")),
        "michael" => Some(pocket!("languages/dutch_24l/embeddings/michael.safetensors", 28515680, "a01d22a2714cb07ccd31322f3994aaa8a8f378c81c8d71c602ea767b470cbe23")),
        "eve" => Some(pocket!("languages/dutch_24l/embeddings/eve.safetensors", 24583512, "862dc233479b8d0490d4d2077511c3b88abe490608e4dc0efadfbb223c440c19")),
        "bill_boerst" => Some(pocket!("languages/dutch_24l/embeddings/bill_boerst.safetensors", 26156376, "8058930b35beefb8315d57d4ffdecda44407c6344cdc60a0fbea4e7fd15e6db5")),
        "peter_yearsley" => Some(pocket!("languages/dutch_24l/embeddings/peter_yearsley.safetensors", 14556464, "34d84ed90d9a172585c983e9c0191bd8b8d4f0fea20373cc7667b2d7facb7164")),
        "stuart_bell" => Some(pocket!("languages/dutch_24l/embeddings/stuart_bell.safetensors", 20258136, "bd0b580e8f8b7b6727eae781261dcb5c2252702c51591341dcd1b7a624fd5570")),
        "caro_davy" => Some(pocket!("languages/dutch_24l/embeddings/caro_davy.safetensors", 20258136, "536a0da77fd480eef480b9946b0ae55840493b24abefde44516cfd169dc4f3de")),
        "giovanni" => Some(pocket!("languages/dutch_24l/embeddings/giovanni.safetensors", 16522552, "cd44ca784de53525d839999de904b78fd9cc070611def369aa22064f315cb641")),
        "lola" => Some(pocket!("languages/dutch_24l/embeddings/lola.safetensors", 21831000, "08e77cde00db928a2f5f83cdb42316486b98e84701087af37672c7e9e600e9e9")),
        "juergen" => Some(pocket!("languages/dutch_24l/embeddings/juergen.safetensors", 24386904, "333f8a3baa06c10dffc0943997b2868a16f2d0ecae91ec1969cdb372a83a69f1")),
        "rafael" => Some(pocket!("languages/dutch_24l/embeddings/rafael.safetensors", 24976728, "a5adc38d92c82e4d672bbb89bde6d30bd5ed0fecffb715faa8472f86b03020b7")),
        "estelle" => Some(pocket!("languages/dutch_24l/embeddings/estelle.safetensors", 30285152, "e4b146dcbcdb5e4d38f6218b115cd68e36fe016db1f10734f77c21fd2c925f5f"))
    }
    FRENCH: ("pocket-tts:french", "xn", Synth::Pocket("base"), &["fr"], 1) [
        pocket!("languages/french/tokenizer.json", 246403, "6211acffe9cb95172f71f0051f18e26ea305b2b32ea00b331ee976551c70887f"),
        pocket!("languages/french/model.safetensors", 219029196, "56366cfed6c25bfcd3bf4c61e66e06efaf52e78a5d06e1dcade1c588495bc699")
    ] {
        "estelle" => Some(pocket!("languages/french/embeddings/estelle.safetensors", 7571256, "d9efd55657f74ba9483caec23f9fd1d155e121b058feef86af3760d54ea8aa15")),
        "alba" => Some(pocket!("languages/french/embeddings/alba.safetensors", 6244152, "4c80b1438668290542068bbc9515abd2c267f4cc86764c6633fcde395d1b2681")),
        "marius" => Some(pocket!("languages/french/embeddings/marius.safetensors", 6244152, "f2b741148f2bc01f617e0aedfc5767f477b150b36f98490fa49f8ed0a39556fd")),
        "javert" => Some(pocket!("languages/french/embeddings/javert.safetensors", 6145848, "de53da3263a749289bfed884faab4aba87541133828af506412f88becd3adbc1")),
        "jean" => Some(pocket!("languages/french/embeddings/jean.safetensors", 6096696, "698dd19a1a4e0ab59f7a82d245caa3130390d1d1d09d49d134c036069b2aceef")),
        "fantine" => Some(pocket!("languages/french/embeddings/fantine.safetensors", 6440760, "2ebba7baef8586851c589226e58414b21386a20dbac4c45746cd4317e51ff57b")),
        "cosette" => Some(pocket!("languages/french/embeddings/cosette.safetensors", 6244152, "e3c3d60c8c494592f03b2e9b1e963a90b6953229b78d6f6889898066129ebc89")),
        "eponine" => Some(pocket!("languages/french/embeddings/eponine.safetensors", 6932280, "8e216220a7e8a69f7aa01ec85db2e63a445f9af6b907c43640a53a1889e6125b")),
        "azelma" => Some(pocket!("languages/french/embeddings/azelma.safetensors", 7178040, "d5f6e1176878323101cecf7595c3a8fd998048a0a5eefb864dbfcc0e453065f8")),
        "anna" => Some(pocket!("languages/french/embeddings/anna.safetensors", 7620408, "7a7fae31e4b0e16102cb2514f96189cdb57c8403f5f7aba2b37aa942e2d03488")),
        "vera" => Some(pocket!("languages/french/embeddings/vera.safetensors", 6686520, "dca0db2aa7d5e63dab39a1826f7a4833b6852057eebb1ce21f4cd0945dce9870")),
        "charles" => Some(pocket!("languages/french/embeddings/charles.safetensors", 6195000, "956942f32745023f512ca99a45514648c8bbf4a4edc5bb5fdcb7c1a5dd5fbf97")),
        "paul" => Some(pocket!("languages/french/embeddings/paul.safetensors", 6833976, "85d2f623d5de93dbc33b56f7cbdb90bfaf100c1a7a0958848326223bc7cda5ed")),
        "george" => Some(pocket!("languages/french/embeddings/george.safetensors", 5900088, "b7513caf686418ec303dfd87dc6ddbcc020df9bf5964cb4afcd0b72b602afa6f")),
        "mary" => Some(pocket!("languages/french/embeddings/mary.safetensors", 5949240, "8d5d4f03bce7660da0ea81d96f8a0ea0913685b21fbbbd7bba714242822368dc")),
        "jane" => Some(pocket!("languages/french/embeddings/jane.safetensors", 7325496, "1482685d8a1a22a7294df650f61293bab353445710e26a60ae057cbf4ad85221")),
        "michael" => Some(pocket!("languages/french/embeddings/michael.safetensors", 7128888, "7dc7c44c71e514fcec8203a310676c410b3a68280dd52f6d60c424d51a8b638a")),
        "eve" => Some(pocket!("languages/french/embeddings/eve.safetensors", 6145848, "b642a43b786fb60571656814cc66f9c24f8a457ea9f727903ea97d647d5ceedb")),
        "bill_boerst" => Some(pocket!("languages/french/embeddings/bill_boerst.safetensors", 6539064, "acf6b6911e12f9e46b35971cdefb5d2a63b9308834a06477b2cc22ec4003ee61")),
        "peter_yearsley" => Some(pocket!("languages/french/embeddings/peter_yearsley.safetensors", 3639088, "ecd54a21b65e9d94964756421b0b2d2742be3075409aeb52806da2ea15b90880")),
        "stuart_bell" => Some(pocket!("languages/french/embeddings/stuart_bell.safetensors", 5064504, "7d5442a128569a5e81e20e1e43866a7773b989438ee2e0f7e2f0a7904672944d")),
        "caro_davy" => Some(pocket!("languages/french/embeddings/caro_davy.safetensors", 5064504, "40db2cb5e47bb98f151d7a3591ae269fd437682c08e4762a231009ac516bb66d")),
        "giovanni" => Some(pocket!("languages/french/embeddings/giovanni.safetensors", 4130608, "b43d37b9ac7c48cb47d7d4bb5b320635b31d4e9d2ff036453414f634305c7896")),
        "lola" => Some(pocket!("languages/french/embeddings/lola.safetensors", 5457720, "751ff3e4cf0a917cf520e8ece16960d588b350b2dcb7463ce5c2ea1d4ee1666a")),
        "juergen" => Some(pocket!("languages/french/embeddings/juergen.safetensors", 6096696, "e511d635b210ca69ca8be39bce6e6dc0f269d6fb1eca7b5c2ccb2e2fd6fde1c8")),
        "rafael" => Some(pocket!("languages/french/embeddings/rafael.safetensors", 6244152, "707877e2e90ffc668a999328895b7eb4f75fb834c92f0d0b606ea7097ab6d530")),
        "daan" => Some(pocket!("languages/french/embeddings/daan.safetensors", 3884848, "2b0282b9597ed5938b8c3f454198e7d491330b07d1514db6db903de71c937c5d"))
    }
    FRENCH_24L: ("pocket-tts:french_24l", "xn", Synth::Pocket("deep"), &["fr"], 3) [
        pocket!("languages/french/tokenizer.json", 246403, "6211acffe9cb95172f71f0051f18e26ea305b2b32ea00b331ee976551c70887f"),
        pocket!("languages/french_24l/model.safetensors", 672178676, "f1d2ac7f063b54b08f8fef5a6c10cd38bc10c3768adaab8c56ab7f7d411ac6e4")
    ] {
        "estelle" => Some(pocket!("languages/french_24l/embeddings/estelle.safetensors", 30285152, "67e6a77965ff80c91755f29319521069ee3f41e70753afd1a64d7a35b54f48af")),
        "alba" => Some(pocket!("languages/french_24l/embeddings/alba.safetensors", 24976728, "bb8d708e00d777bd44861ad28edb3fe00f3205ccb113704e0fd9870a578f5387")),
        "marius" => Some(pocket!("languages/french_24l/embeddings/marius.safetensors", 24976728, "c463c3348fceb508711d94ff5010c318b121ea8aba0f54b5f54ed0fc144a6850")),
        "javert" => Some(pocket!("languages/french_24l/embeddings/javert.safetensors", 24583512, "6c30f034e620ded18587db9d7cf0c6e7d1b5c61b4088d1a207c3d8565052d698")),
        "jean" => Some(pocket!("languages/french_24l/embeddings/jean.safetensors", 24386904, "2424e1897d68d1c1cb7289247b50274714fe95eef634f868c766e3c1523183a4")),
        "fantine" => Some(pocket!("languages/french_24l/embeddings/fantine.safetensors", 25763160, "3214baeae7a957c05063a04957bb23fee45c1761ca967451f0453d4d7cfd31ab")),
        "cosette" => Some(pocket!("languages/french_24l/embeddings/cosette.safetensors", 24976728, "09627bf6a2d7f03e4de94c80311f19bcb3b29e4f4c9982cd7863efd7d3e2a875")),
        "eponine" => Some(pocket!("languages/french_24l/embeddings/eponine.safetensors", 27729248, "38d4eaadfb582b84b9cd2cba54341dccb63a926db4427cc9e93aca413c26b33a")),
        "azelma" => Some(pocket!("languages/french_24l/embeddings/azelma.safetensors", 28712288, "ee78f2c9ce2025b6720ed72a46dfe1468f5dc7a76c024154ab6cc7e213b0cd43")),
        "anna" => Some(pocket!("languages/french_24l/embeddings/anna.safetensors", 30481760, "d296b13111b7c6bdc6ba03a38ae0424c34e2c6432f8ed9d772f5c8509752eb09")),
        "vera" => Some(pocket!("languages/french_24l/embeddings/vera.safetensors", 26746208, "7e7100f86bca8595b2cf5d42357d3cb563364e97e0038f8668ed6078e8ea71df")),
        "charles" => Some(pocket!("languages/french_24l/embeddings/charles.safetensors", 24780120, "38bbe043051d15f78d7a11f583d5186b68229abeb8ea767ac212d8faf1e1f010")),
        "paul" => Some(pocket!("languages/french_24l/embeddings/paul.safetensors", 27336032, "efe89bf38ecf9f3b4a6fe3b44a1c1eb89e31c4fc0e33d75b6b2ecd61f0df40c8")),
        "george" => Some(pocket!("languages/french_24l/embeddings/george.safetensors", 23600472, "12e99f90631aeabf0c964c856610a2cdf475a87f332c9e52465cf1f372502fcc")),
        "mary" => Some(pocket!("languages/french_24l/embeddings/mary.safetensors", 23797080, "4cc65e735b683ac0481e36e5bac6f2ea386929d3e424db97604bff444d2561ad")),
        "jane" => Some(pocket!("languages/french_24l/embeddings/jane.safetensors", 29302112, "50966dedc66c214aa3aeabafc0447e348505165eea196258ae5792a7316b1db6")),
        "michael" => Some(pocket!("languages/french_24l/embeddings/michael.safetensors", 28515680, "2adc7994ad3fb6996665b14f1b7a01fc20092c7b6e559b0b5a2aaffd6e8af25e")),
        "eve" => Some(pocket!("languages/french_24l/embeddings/eve.safetensors", 24583512, "4c83e0cc5873de73bc80d73fd1e61fc66407d05864471aa009daadb7d7fcaeeb")),
        "bill_boerst" => Some(pocket!("languages/french_24l/embeddings/bill_boerst.safetensors", 26156376, "44d9b4afe8b4e490816015832f4306a6a05a9be1f461b62e858651aa7386eb54")),
        "peter_yearsley" => Some(pocket!("languages/french_24l/embeddings/peter_yearsley.safetensors", 14556464, "efe9d2db1c290fa7b901fc686f117bf0c0d96df875f421f5f13916c94326fbf2")),
        "stuart_bell" => Some(pocket!("languages/french_24l/embeddings/stuart_bell.safetensors", 20258136, "f51c99d00a901d76838b54c12ebb4e01f2e72063614740bb6b074e6faaae99b4")),
        "caro_davy" => Some(pocket!("languages/french_24l/embeddings/caro_davy.safetensors", 20258136, "13998862582950dcac2f211d08a1f5798b65367569caa2b5e5b9d869e223e4f1")),
        "giovanni" => Some(pocket!("languages/french_24l/embeddings/giovanni.safetensors", 16522552, "4ea0f16351819cc04ae15b1c346f184d2effc0e40128ee538988b755f8054c66")),
        "lola" => Some(pocket!("languages/french_24l/embeddings/lola.safetensors", 21831000, "7e69c2618c1a5f671a2a226392c99012aca11ba592ef74d53adbdf350d3a1f9f")),
        "juergen" => Some(pocket!("languages/french_24l/embeddings/juergen.safetensors", 24386904, "89df600785ec108e136ab6d7d4bcee2509cab4054c6c088cbcb5ef5ba7d8662c")),
        "rafael" => Some(pocket!("languages/french_24l/embeddings/rafael.safetensors", 24976728, "355340961b397b4d1bc1f4e68086c15f0dd9bac8962d526d91d31f2a070894bd")),
        "daan" => Some(pocket!("languages/french_24l/embeddings/daan.safetensors", 15539512, "60f57792f1422be7abb892627aa5ab04323583874d89b6acb008ce9c3e724dc6"))
    }
    GERMAN: ("pocket-tts:german", "xn", Synth::Pocket("base"), &["de"], 1) [
        pocket!("languages/german/tokenizer.json", 245966, "2d77849811e3d1b6ae80e5b11b203f57e1847901104d8a0573b34f46f8dddb53"),
        pocket!("languages/german/model.safetensors", 219029196, "9fe42605604832349e3f495177bde56b77ae8fee73b2ed4b63236092ccde7621")
    ] {
        "juergen" => Some(pocket!("languages/german/embeddings/juergen.safetensors", 6096696, "65104a25b2aa797c50b2cee555cb75deb6abba10169168b95857227a054126d1")),
        "alba" => Some(pocket!("languages/german/embeddings/alba.safetensors", 6244152, "e34da39d613abe74a8a255426c816738372f085a83604c0c441845d7ae6c8192")),
        "marius" => Some(pocket!("languages/german/embeddings/marius.safetensors", 6244152, "1919d2fed89aa8f894753569fe15079f20abc4c9859ed9da889c8b282b244449")),
        "javert" => Some(pocket!("languages/german/embeddings/javert.safetensors", 6145848, "c6ed2465f41a015d78c4dee4be1d4a517e25db3cb43e944e27f984e70006822f")),
        "jean" => Some(pocket!("languages/german/embeddings/jean.safetensors", 6096696, "edc98158f39c0dfb73d5e461289dcb163b47f2350dbaead5032263d73cd28c2b")),
        "fantine" => Some(pocket!("languages/german/embeddings/fantine.safetensors", 6440760, "b77367001a30d0862e83741f19ba9263870d882310e19a0cac3ba8befe406b04")),
        "cosette" => Some(pocket!("languages/german/embeddings/cosette.safetensors", 6244152, "193030388c5b3046f711926ab42181a414b775e99477119e9503d0e59ad4b334")),
        "eponine" => Some(pocket!("languages/german/embeddings/eponine.safetensors", 6932280, "73cddc2c86df453d4a0d8be05814a9e9d8c050be03cf2ce8bd9df0624c4c8a57")),
        "azelma" => Some(pocket!("languages/german/embeddings/azelma.safetensors", 7178040, "0df5e6ab44f1adccd6717ddac4444a8a82e25bb9b2ef98c73aa20fd033cf87cb")),
        "anna" => Some(pocket!("languages/german/embeddings/anna.safetensors", 7620408, "54e036b70a09478ed11a5108c1e651c6d59ddd63db8191ad9b8264c0cc0d677e")),
        "vera" => Some(pocket!("languages/german/embeddings/vera.safetensors", 6686520, "b3e44170a5a4fa97ecdabaac23706cc06e03bd3e9c0492b2aa43582c6cdc18cc")),
        "charles" => Some(pocket!("languages/german/embeddings/charles.safetensors", 6195000, "81199ad1a12f63dc2d47df1da3c55ca010cfe9e222ddffbeea056c372450af0b")),
        "paul" => Some(pocket!("languages/german/embeddings/paul.safetensors", 6833976, "3b4afcddd3c88a4daa3a19a8e3d84a1c08cb06483442d3623d10bd00bdbe9bf5")),
        "george" => Some(pocket!("languages/german/embeddings/george.safetensors", 5900088, "a6c1a5b927b8481dbac08beada45f00b478716aeaf81f080f98c6ba04e65c12b")),
        "mary" => Some(pocket!("languages/german/embeddings/mary.safetensors", 5949240, "aa2f706eeed7ff410778b3e23070b8f6dd27c27460b76cdd1baef4f7d7d61da5")),
        "jane" => Some(pocket!("languages/german/embeddings/jane.safetensors", 7325496, "bd1bc91fd38a724b14f5c9cb4d67327f968568beb28d72fe7bb81f0fba75b685")),
        "michael" => Some(pocket!("languages/german/embeddings/michael.safetensors", 7128888, "cf14510456e4a0047160f052ccaa35a24b012eddf260b593b64dfa9fa1fe6d73")),
        "eve" => Some(pocket!("languages/german/embeddings/eve.safetensors", 6145848, "de30237de9ab96251ca7d73746f1ecc8184b91b8f025f8c06096f7a33afe7bbf")),
        "bill_boerst" => Some(pocket!("languages/german/embeddings/bill_boerst.safetensors", 6539064, "15c4f662fdd05a1d379a589466ce31a4fa34ebdec9a3e9d94ec6ef5d8a1efbd1")),
        "peter_yearsley" => Some(pocket!("languages/german/embeddings/peter_yearsley.safetensors", 3639088, "50360c335454f22bb80353e83070f33ccb08d7223449855f4078a3ebce6ca70d")),
        "stuart_bell" => Some(pocket!("languages/german/embeddings/stuart_bell.safetensors", 5064504, "60062fc7b9f52bcdf7cfdfc574abb84e476595979283bdadfcd53cf6b5b3e384")),
        "caro_davy" => Some(pocket!("languages/german/embeddings/caro_davy.safetensors", 5064504, "1f19753a2d06366db2dc261bf9026f582836cde579fea9857a21e9f28c474362")),
        "giovanni" => Some(pocket!("languages/german/embeddings/giovanni.safetensors", 4130608, "479b21d57d3fc2d0d6350ecdd265950f7fe7845c1a3da38dbc40414930a1c649")),
        "lola" => Some(pocket!("languages/german/embeddings/lola.safetensors", 5457720, "66466f5601e1420824a7f5bb852c8807532d38cd8e29002e936b98bfb0e59a24")),
        "rafael" => Some(pocket!("languages/german/embeddings/rafael.safetensors", 6244152, "cfb9c09eaf7219cb5ad0869c230b093fce9b459e2d3c4a6bfdddbca75e0702ae")),
        "daan" => Some(pocket!("languages/german/embeddings/daan.safetensors", 3884848, "1ab0faf983edda0f314db4c843e162858b7f424fe530ec93e7d78379ab3c8b6b")),
        "estelle" => Some(pocket!("languages/german/embeddings/estelle.safetensors", 7571256, "ea90dd538585661872343983fdf5ccff64e0013d749675d7dff81fcfe4dbe747"))
    }
    GERMAN_24L: ("pocket-tts:german_24l", "xn", Synth::Pocket("deep"), &["de"], 3) [
        pocket!("languages/german/tokenizer.json", 245966, "2d77849811e3d1b6ae80e5b11b203f57e1847901104d8a0573b34f46f8dddb53"),
        pocket!("languages/german_24l/model.safetensors", 672178676, "78d0155b017a6d1222989af521c60d7df5b4a179fa70ef65ce0379b5a1a59312")
    ] {
        "juergen" => Some(pocket!("languages/german_24l/embeddings/juergen.safetensors", 24386904, "d675f5b06f7816bdcd921abf4a4ec5916e30557391372d36747f70852b503f3a")),
        "alba" => Some(pocket!("languages/german_24l/embeddings/alba.safetensors", 24976728, "d625caeb4cf50dc6b16239801a92e437a4fbcd5f85026c3206a5eb90c56db583")),
        "marius" => Some(pocket!("languages/german_24l/embeddings/marius.safetensors", 24976728, "ed4c2ae81d3bd9775fb3acea73600a26b8ce7f3a438fd35bea5071a3d18eec2f")),
        "javert" => Some(pocket!("languages/german_24l/embeddings/javert.safetensors", 24583512, "ad3f3cc68cd7e22a062559eeffcb4b0006aac63e89ac31cb815a9405d7ccdae3")),
        "jean" => Some(pocket!("languages/german_24l/embeddings/jean.safetensors", 24386904, "e32277b1d12299ae0291d61e024344dce41c73155aa99621ae59ccfc2498d8ff")),
        "fantine" => Some(pocket!("languages/german_24l/embeddings/fantine.safetensors", 25763160, "20aa560b847646490af3958a25740e57cee891155702bcfa04569edffcc193cf")),
        "cosette" => Some(pocket!("languages/german_24l/embeddings/cosette.safetensors", 24976728, "6edb5472c70fe0eb8331a32a9df39586ba1fa3c67ef71146f10bcb3409fa834c")),
        "eponine" => Some(pocket!("languages/german_24l/embeddings/eponine.safetensors", 27729248, "91caf7f5984097a4c68a816d6005450cac342b33ee6e633e9e494c505c58ef74")),
        "azelma" => Some(pocket!("languages/german_24l/embeddings/azelma.safetensors", 28712288, "ff254408cd713f0e518f11899a79a4ccde58b04e30dbf7e4cf4d5caecef1da24")),
        "anna" => Some(pocket!("languages/german_24l/embeddings/anna.safetensors", 30481760, "331272c9027cac45762a152832178d8963e411849d13dc4f235c76d421202e24")),
        "vera" => Some(pocket!("languages/german_24l/embeddings/vera.safetensors", 26746208, "98dcdff9f51b6e8e087121dcb586ce9466637b4fd4708cb3834f19af58959abe")),
        "charles" => Some(pocket!("languages/german_24l/embeddings/charles.safetensors", 24780120, "af523af0bbc1e6f8c87ec4385f245adaf79b0d603a00c01da6b1de6987d8aa83")),
        "paul" => Some(pocket!("languages/german_24l/embeddings/paul.safetensors", 27336032, "fd84ba4049bf2f6da4d2c11580527789c912a0d06fee2ed88f356ed584cc6d52")),
        "george" => Some(pocket!("languages/german_24l/embeddings/george.safetensors", 23600472, "5a75006ce98936656c66d0450978ed20c44da5d26ad1674613faa6ed7d685531")),
        "mary" => Some(pocket!("languages/german_24l/embeddings/mary.safetensors", 23797080, "7334fc1c997b77344f5d134d5b1182b801d46f26158d066cb4a47b6398a20391")),
        "jane" => Some(pocket!("languages/german_24l/embeddings/jane.safetensors", 29302112, "e159b02199a76e44623fd8e7a80f59ae6c0ada1af1cc30dff2f8aa45ea0f66c6")),
        "michael" => Some(pocket!("languages/german_24l/embeddings/michael.safetensors", 28515680, "3275ac3995f71261c13b114dd1ef57565982020638281778125428336d1d3896")),
        "eve" => Some(pocket!("languages/german_24l/embeddings/eve.safetensors", 24583512, "b734cfed90bfb86494f7f892b219bf9c85be1bc7dd3dde1ac6b997cd2a69cba7")),
        "bill_boerst" => Some(pocket!("languages/german_24l/embeddings/bill_boerst.safetensors", 26156376, "f1a0b36a39c8fb34cf9674552953934c0410ba1242f4b6ef9a7f6cd253729230")),
        "peter_yearsley" => Some(pocket!("languages/german_24l/embeddings/peter_yearsley.safetensors", 14556464, "d8e6b03a3bb44b94fba94291f8ab59604bb2d50453ef29a0b85950beae1b27f7")),
        "stuart_bell" => Some(pocket!("languages/german_24l/embeddings/stuart_bell.safetensors", 20258136, "e844be6174d18fb8b4f098b44b7005bd1700146923dee4c4630fe977904e227c")),
        "caro_davy" => Some(pocket!("languages/german_24l/embeddings/caro_davy.safetensors", 20258136, "19cf2360ffcd67cd68a9ada5105b4ffc697cc61d4df6542a6be6e65b3d02dd18")),
        "giovanni" => Some(pocket!("languages/german_24l/embeddings/giovanni.safetensors", 16522552, "307ec45b35f38b84a9ac3792cbabeb3b2dfd97b7c75fd7565f98d5789d5f4308")),
        "lola" => Some(pocket!("languages/german_24l/embeddings/lola.safetensors", 21831000, "70a6af6d2c48a0f3fcc89248a344744ecb366ad3f48a4459bca593de9c5d1fed")),
        "rafael" => Some(pocket!("languages/german_24l/embeddings/rafael.safetensors", 24976728, "fc08604f8ea963d1aec20027430ebd46daf3761a5a19a113b92f145360ea45ff")),
        "daan" => Some(pocket!("languages/german_24l/embeddings/daan.safetensors", 15539512, "1288dfd1e431701d899832df20ad77beb7bd17cc5451057124d665d9ac054eaa")),
        "estelle" => Some(pocket!("languages/german_24l/embeddings/estelle.safetensors", 30285152, "a9bf861ee468ff0e78cc7103afb14e472b4260e112f180a165fee419561d463a"))
    }
    ITALIAN: ("pocket-tts:italian", "xn", Synth::Pocket("base"), &["it"], 1) [
        pocket!("languages/italian/tokenizer.json", 246586, "4bc1c0d4d54f9480183e94c94cfabf74fd89b0912537d4ef607d1982c4a381ec"),
        pocket!("languages/italian/model.safetensors", 219029196, "16365c43eaabee9b222cd414d6a48f0976b4800a21fe5d55253f645eff7eeb1f")
    ] {
        "giovanni" => Some(pocket!("languages/italian/embeddings/giovanni.safetensors", 4130608, "5cede7852c7076f611750e4a8d3c95d19c6386852abc55940b3279f775fc5f9b")),
        "alba" => Some(pocket!("languages/italian/embeddings/alba.safetensors", 6244152, "259cc88884106f291c7bbff3139da1cc55bd1cdf57e7c988dcbd35818b35e105")),
        "marius" => Some(pocket!("languages/italian/embeddings/marius.safetensors", 6244152, "f0ff88d23b2afb0f6ecb8f028b1c616a71295531a867746eb5a39561520b1cd9")),
        "javert" => Some(pocket!("languages/italian/embeddings/javert.safetensors", 6145848, "9e2bfcc88a8c7b3b364b955376cecf1ddffdfd3c9974aa318bcd817343c9b521")),
        "jean" => Some(pocket!("languages/italian/embeddings/jean.safetensors", 6096696, "ffd5f2ea6323967270be8ab625b719bac3244f954e75e45d7f3dde49703bc7b6")),
        "fantine" => Some(pocket!("languages/italian/embeddings/fantine.safetensors", 6440760, "f7d900d34f3d4709ea3138d74a5d31956a0d78f7395b9fe1e758d754402622ed")),
        "cosette" => Some(pocket!("languages/italian/embeddings/cosette.safetensors", 6244152, "5e5000174fd46e5c84fbe9b72cd26313642519c29d46ff5e7b6f3ff3afd30942")),
        "eponine" => Some(pocket!("languages/italian/embeddings/eponine.safetensors", 6932280, "c199f2a04f4c101ebe573b7c978c47cdf2c8c626a5539cb73fda6c5a8b385a8f")),
        "azelma" => Some(pocket!("languages/italian/embeddings/azelma.safetensors", 7178040, "8a1e0b615b9761f2665d4af6f9f8c5677d8527b15d7dc20829fa50157dac5fbe")),
        "anna" => Some(pocket!("languages/italian/embeddings/anna.safetensors", 7620408, "d980145802244a61136c4221b3b9a97935ce914e23c18c866df9446b77b8dbde")),
        "vera" => Some(pocket!("languages/italian/embeddings/vera.safetensors", 6686520, "54f01613af6cf8ae4e9896f3a31207ccd3535b0e2f12db94591ed1423bac855a")),
        "charles" => Some(pocket!("languages/italian/embeddings/charles.safetensors", 6195000, "44d15fcbd75a80db6b73da991f57f5b0e581fabaa24d5d09b552866dacb2204a")),
        "paul" => Some(pocket!("languages/italian/embeddings/paul.safetensors", 6833976, "a98133aa0a75c221026e97cf7f6368f248301905f75fdcf6e4ccd79f6ae57139")),
        "george" => Some(pocket!("languages/italian/embeddings/george.safetensors", 5900088, "14bfdfb5dbdc9ffab3eb457489aa60d586aaaa87fb381db10c598ca4b60b3a98")),
        "mary" => Some(pocket!("languages/italian/embeddings/mary.safetensors", 5949240, "1204c4898ccc02a91f9d1d560d99ff12617be985313583202c4e49c4cf0386be")),
        "jane" => Some(pocket!("languages/italian/embeddings/jane.safetensors", 7325496, "b9787a3a8e3d3e608c493bd24ec2880fe65717807f938a8c1565c126590acdc4")),
        "michael" => Some(pocket!("languages/italian/embeddings/michael.safetensors", 7128888, "fcb8bcbfe18f9875f2aa6c5d404972f7e46f9a9e155ecf88967d82cbc53dd143")),
        "eve" => Some(pocket!("languages/italian/embeddings/eve.safetensors", 6145848, "19bf7611b446437d8b134060f2f8256739f4c14b07dd289c531edc6811a4d330")),
        "bill_boerst" => Some(pocket!("languages/italian/embeddings/bill_boerst.safetensors", 6539064, "5aa040787c4d22ca349dbf4b6ccf1f664a9bf5ee12cf51b436ec73721d715ed9")),
        "peter_yearsley" => Some(pocket!("languages/italian/embeddings/peter_yearsley.safetensors", 3639088, "1dce605726cfe85afa3ff0123011644e8ffcc8f02a58199c8606642a2c4698a0")),
        "stuart_bell" => Some(pocket!("languages/italian/embeddings/stuart_bell.safetensors", 5064504, "ec0b8709bde934e65be2b2ebb791170ec2e5914012a1bf478e802d873ec41495")),
        "caro_davy" => Some(pocket!("languages/italian/embeddings/caro_davy.safetensors", 5064504, "58817a09c7caf0febddef1780111326f3d80fbc26e0ad585f7a033b09f208acf")),
        "lola" => Some(pocket!("languages/italian/embeddings/lola.safetensors", 5457720, "69ce023d783aec45a17adc8aa5ea3716d35b617aba42f7deae12f7b039dc90f1")),
        "juergen" => Some(pocket!("languages/italian/embeddings/juergen.safetensors", 6096696, "686555d24c33417b662b4ebbf76a7695bad83e5fe1488eca27a29e10d32feb97")),
        "rafael" => Some(pocket!("languages/italian/embeddings/rafael.safetensors", 6244152, "53dda7a1d4e487f536ef6e3fce8ba8811debab252f9fd78e34f04905ce435cda")),
        "daan" => Some(pocket!("languages/italian/embeddings/daan.safetensors", 3884848, "dd2b8bf5f6540652fb51c81bb32c8b48a2c7c3a440fc182383445fcea281ec99")),
        "estelle" => Some(pocket!("languages/italian/embeddings/estelle.safetensors", 7571256, "1c687bac16e3e1d0911c633c528728a6544a17ec6125697b61d7a517a7533f85"))
    }
    ITALIAN_24L: ("pocket-tts:italian_24l", "xn", Synth::Pocket("deep"), &["it"], 3) [
        pocket!("languages/italian/tokenizer.json", 246586, "4bc1c0d4d54f9480183e94c94cfabf74fd89b0912537d4ef607d1982c4a381ec"),
        pocket!("languages/italian_24l/model.safetensors", 672178676, "6a751f14c46c6d623d5bfc105cd816c1b96d37dd4566553032d940187bfd2944")
    ] {
        "giovanni" => Some(pocket!("languages/italian_24l/embeddings/giovanni.safetensors", 16522552, "5f393cc6b48c14dfacb7f802a02a72f4f5bb06bc8f07c11efc781b2ef68421ae")),
        "alba" => Some(pocket!("languages/italian_24l/embeddings/alba.safetensors", 24976728, "da86e31f7eddb045153834f67dea33818aa554b0e3e6dea8960ce093d6511219")),
        "marius" => Some(pocket!("languages/italian_24l/embeddings/marius.safetensors", 24976728, "35f62c102f21e1014e8d1e3f5c3a46f7a21ba06ee5d289025f36d5c108b0f85d")),
        "javert" => Some(pocket!("languages/italian_24l/embeddings/javert.safetensors", 24583512, "987cf1ac6c388f8194536236819ae3dc675109d50b04b7ee4b6c6f0c16833070")),
        "jean" => Some(pocket!("languages/italian_24l/embeddings/jean.safetensors", 24386904, "10bded36f9f176a674f724e2255b17282fea1ee2bf225f12b550504346d93ee8")),
        "fantine" => Some(pocket!("languages/italian_24l/embeddings/fantine.safetensors", 25763160, "7c7e9d90ecb2100ab4ed357b95749181e5301fdb0a7809a1a7a69c53b8b19d71")),
        "cosette" => Some(pocket!("languages/italian_24l/embeddings/cosette.safetensors", 24976728, "d30ffe02ee8f9f958fe7547f32f833f0d84cf45281c502c324a80e0ef3b6a90b")),
        "eponine" => Some(pocket!("languages/italian_24l/embeddings/eponine.safetensors", 27729248, "e101b3de303fed3f1bd99eeea010b6d8e21a92c2b6aca18752c07ca4fa70e1cd")),
        "azelma" => Some(pocket!("languages/italian_24l/embeddings/azelma.safetensors", 28712288, "85e7c771e24cb94d0af58d9e202b8c65213b9f07bcd018fd7fb367aa1a66c83b")),
        "anna" => Some(pocket!("languages/italian_24l/embeddings/anna.safetensors", 30481760, "decec1e0627587dbb574ffe8e4ddd50eadeb746fa17c9ee779a44678db0ae47e")),
        "vera" => Some(pocket!("languages/italian_24l/embeddings/vera.safetensors", 26746208, "133c5ba285c5aef4973f984f26d3d1153009a8ff4533080b135d3447fd4cf0c1")),
        "charles" => Some(pocket!("languages/italian_24l/embeddings/charles.safetensors", 24780120, "ac5a392b140e369f30fe80ba9928dc749f07da207eb3c8f542ded4cc52bd4a16")),
        "paul" => Some(pocket!("languages/italian_24l/embeddings/paul.safetensors", 27336032, "7ab62825e6398618063d851e54db6c99f72c79d235307d85746c2eeb683b429e")),
        "george" => Some(pocket!("languages/italian_24l/embeddings/george.safetensors", 23600472, "06bc30b189fca3f115072e3d0ee7bbed9fb3b84f0d6162ed2334d4f7515a34a6")),
        "mary" => Some(pocket!("languages/italian_24l/embeddings/mary.safetensors", 23797080, "9b928b552e0759fa634da0b8dda4fc2920d4842bf56c43560278ab4994253dd5")),
        "jane" => Some(pocket!("languages/italian_24l/embeddings/jane.safetensors", 29302112, "8205fe94e961cdabb964cfb58ea4de9da4772d811c8d0327626c31d8c65d8c4e")),
        "michael" => Some(pocket!("languages/italian_24l/embeddings/michael.safetensors", 28515680, "2756f98a8806419b465fe2b99c9cdde8b466fbb694d27cfbde3111a73cc0a2e4")),
        "eve" => Some(pocket!("languages/italian_24l/embeddings/eve.safetensors", 24583512, "5635abd23ac9536d9cf1e8b4998fe1af35aeacede8feb324bc453f9a2920981c")),
        "bill_boerst" => Some(pocket!("languages/italian_24l/embeddings/bill_boerst.safetensors", 26156376, "1722c450b60d34ef2a8b831d6108d6e6eec868abed2764254883ede639c34149")),
        "peter_yearsley" => Some(pocket!("languages/italian_24l/embeddings/peter_yearsley.safetensors", 14556464, "76dd430b9520b9516651ac9b193f896162e8cc76bd2dc3367e9024b135bd6220")),
        "stuart_bell" => Some(pocket!("languages/italian_24l/embeddings/stuart_bell.safetensors", 20258136, "ea7c9ac1f7349340062d3afbe4352e79dd9d631c73d1d1a46661fb5f94f9dd92")),
        "caro_davy" => Some(pocket!("languages/italian_24l/embeddings/caro_davy.safetensors", 20258136, "21f79e998711b41976d740c66dd2668d7859bed1038f89961d19835a35fb4fcb")),
        "lola" => Some(pocket!("languages/italian_24l/embeddings/lola.safetensors", 21831000, "a74fee2b424b42842175aba0f2e65e28824ea2b5beacbd2f8a03ca95feda3543")),
        "juergen" => Some(pocket!("languages/italian_24l/embeddings/juergen.safetensors", 24386904, "8fcdd5e4236bd2630c81e223e79e2800b68dff1dc4a2017d300f6049392537f8")),
        "rafael" => Some(pocket!("languages/italian_24l/embeddings/rafael.safetensors", 24976728, "1386990aeb99da9ad1868b58d63b306a12676b87fd96a06f227cccb39697d9e7")),
        "daan" => Some(pocket!("languages/italian_24l/embeddings/daan.safetensors", 15539512, "c80b266e1b1269b085753eb9522fb669cc34dc16a5517819c68fe7d7c26a2cf5")),
        "estelle" => Some(pocket!("languages/italian_24l/embeddings/estelle.safetensors", 30285152, "5efebf9626bfc05af7223d36f9332d4065b873c8d3ce1e7d1c66eec74b2d840f"))
    }
    PORTUGUESE: ("pocket-tts:portuguese", "xn", Synth::Pocket("base"), &["pt"], 1) [
        pocket!("languages/portuguese/tokenizer.json", 247014, "b33e269f7f042a763080d71ba087d74d2f6759674b238a723c028e436b1a25ab"),
        pocket!("languages/portuguese/model.safetensors", 219029196, "28e20f32515ba8bd0eaec69671f11f8921414fcdc375aa072fa09f46cc1057c5")
    ] {
        "rafael" => Some(pocket!("languages/portuguese/embeddings/rafael.safetensors", 6244152, "5aadaa0adf8d4c095f8c90cd2ece0006bbd5c66325ed01af9f955ddc8a2b5236")),
        "alba" => Some(pocket!("languages/portuguese/embeddings/alba.safetensors", 6244152, "494d52b7f3b91ed4ff3dec90b44a7f985194485cf5c46cf903867ae8fdc6d2aa")),
        "marius" => Some(pocket!("languages/portuguese/embeddings/marius.safetensors", 6244152, "9f6cc305d08f6652aa15ff0ac17c216bcd17a3fe50432afc0bcab6cd4573cbdd")),
        "javert" => Some(pocket!("languages/portuguese/embeddings/javert.safetensors", 6145848, "1c8cb25be8928811ab7632a0a915f88ef52d05447352ac5d9fee679b62715224")),
        "jean" => Some(pocket!("languages/portuguese/embeddings/jean.safetensors", 6096696, "9ee74e7ec6b7b41c4d4b143817c8270aeccfd959187045456eea677aced507d7")),
        "fantine" => Some(pocket!("languages/portuguese/embeddings/fantine.safetensors", 6440760, "0934eabaa5fa5fe12535614c136bf4d073d4fe1085124495b4866011a02b4a11")),
        "cosette" => Some(pocket!("languages/portuguese/embeddings/cosette.safetensors", 6244152, "16e51cd604da0e426ac417efe38e853f0d10caa31f6c1f0e94e1c58f302be98d")),
        "eponine" => Some(pocket!("languages/portuguese/embeddings/eponine.safetensors", 6932280, "bf074c83a0741555e28abd3a6ad7fb195a90bdeae1d18b4f414ac43077cf46bc")),
        "azelma" => Some(pocket!("languages/portuguese/embeddings/azelma.safetensors", 7178040, "8b26e719afe49fda3c6b1a23aa1e11e1c842c466ec83f83df016df2f12155270")),
        "anna" => Some(pocket!("languages/portuguese/embeddings/anna.safetensors", 7620408, "6933387edee7aee630834fe2e8bd40a4bf73b5e364da997388fd5de1cb8f5b5d")),
        "vera" => Some(pocket!("languages/portuguese/embeddings/vera.safetensors", 6686520, "8f802122e2970eb3ae7f193ba3b6604f8da3cc4d59f932e5b30a6fae995dfdeb")),
        "charles" => Some(pocket!("languages/portuguese/embeddings/charles.safetensors", 6195000, "26654297467c0a3541a37c8e64be9cbad7a78d86bc8f8b51e58874e7eecfd800")),
        "paul" => Some(pocket!("languages/portuguese/embeddings/paul.safetensors", 6833976, "08c2e7e31b232866c124c312af8e34daf35e867782b2cd5271fde4b4b3c79002")),
        "george" => Some(pocket!("languages/portuguese/embeddings/george.safetensors", 5900088, "8e37c8fd8839aab501bdc0c30c8e4d37996e62fb66c063d3e54c80c98b4b6ea5")),
        "mary" => Some(pocket!("languages/portuguese/embeddings/mary.safetensors", 5949240, "148e07e6297293af34ea09bcbe2039eb703060c6650122f7de1dd116d4a94226")),
        "jane" => Some(pocket!("languages/portuguese/embeddings/jane.safetensors", 7325496, "161d4cc6b023d20207220d3687e42d41847c1f823956062646b0c9e22705805e")),
        "michael" => Some(pocket!("languages/portuguese/embeddings/michael.safetensors", 7128888, "07b19d1897d626a8456a9c58e76461bb8d21289f42b594b9c05ec7b4091cb8b2")),
        "eve" => Some(pocket!("languages/portuguese/embeddings/eve.safetensors", 6145848, "86840ca3163b6050212ff37e9048575581aff75b74fb40d74ae2f52e6366fc7a")),
        "bill_boerst" => Some(pocket!("languages/portuguese/embeddings/bill_boerst.safetensors", 6539064, "955d3ddd5455ecde43fbf92bbb48d90a6c50ddce4cacd369cb20dab002abaa0c")),
        "peter_yearsley" => Some(pocket!("languages/portuguese/embeddings/peter_yearsley.safetensors", 3639088, "dbbaf9f0f8f352ca95d7817d49343c5af7d1fc76855e9be8ab7bda398d78fcaf")),
        "stuart_bell" => Some(pocket!("languages/portuguese/embeddings/stuart_bell.safetensors", 5064504, "5a6ce1b11af8d644e81f0daae1a77b463316abd565468cb7424bd28172cd77e7")),
        "caro_davy" => Some(pocket!("languages/portuguese/embeddings/caro_davy.safetensors", 5064504, "1c6ad7eb3746121912edda71d26e411f4a3150c0080c07147bccf07e84765df2")),
        "giovanni" => Some(pocket!("languages/portuguese/embeddings/giovanni.safetensors", 4130608, "8ef09c84eea9f9b8a6fbea92518815514a09f59cc63a8bb1273ac67ef00e3b73")),
        "lola" => Some(pocket!("languages/portuguese/embeddings/lola.safetensors", 5457720, "0169b537f8a562907eacba75bfa35ce645fa88f9f2e7da3b29aa35af8ac10bad")),
        "juergen" => Some(pocket!("languages/portuguese/embeddings/juergen.safetensors", 6096696, "ae44184a02029b6d1a560b4938dcffdd27c1acb2cbf2ffd5cc92d3e817617ac9")),
        "daan" => Some(pocket!("languages/portuguese/embeddings/daan.safetensors", 3884848, "4d23f588aa628e969db64478d82a0b0186e4805466fd97a78b3a772d00cf9f69")),
        "estelle" => Some(pocket!("languages/portuguese/embeddings/estelle.safetensors", 7571256, "3272dfb763dab2f834357b583c603654ac6752a916fb47253c7a186591525e63"))
    }
    PORTUGUESE_24L: ("pocket-tts:portuguese_24l", "xn", Synth::Pocket("deep"), &["pt"], 3) [
        pocket!("languages/portuguese/tokenizer.json", 247014, "b33e269f7f042a763080d71ba087d74d2f6759674b238a723c028e436b1a25ab"),
        pocket!("languages/portuguese_24l/model.safetensors", 672178676, "ce7911fe914d055e55dcb8dcc973f735d9f51d09fe6fec4fe35d80ac2c9d9670")
    ] {
        "rafael" => Some(pocket!("languages/portuguese_24l/embeddings/rafael.safetensors", 24976728, "a786e0035e6dd6655259164172e7feeb58a519bf072db83dd034a0d39c85433f")),
        "alba" => Some(pocket!("languages/portuguese_24l/embeddings/alba.safetensors", 24976728, "b2c5226cf0cc08311f7213a61919a6238a58035e0ea7195351477bd4e1376018")),
        "marius" => Some(pocket!("languages/portuguese_24l/embeddings/marius.safetensors", 24976728, "b8e6feb59bccdd2b2f661f6b23e1bc0630a8abd717e93c483b94e0ab6657df75")),
        "javert" => Some(pocket!("languages/portuguese_24l/embeddings/javert.safetensors", 24583512, "9001750c6dfb34505b21fad89b204185670abdad94bda1b7cf11ef1fd5b4bfb2")),
        "jean" => Some(pocket!("languages/portuguese_24l/embeddings/jean.safetensors", 24386904, "3b32a3f4d4071182a092aaa2f1e6a36d3581b49b591c3aecdb52e159fcf3e324")),
        "fantine" => Some(pocket!("languages/portuguese_24l/embeddings/fantine.safetensors", 25763160, "31a090e96b8001d239eda188f916a43ba9753070f8eaa65da1dcb872b71944a1")),
        "cosette" => Some(pocket!("languages/portuguese_24l/embeddings/cosette.safetensors", 24976728, "3726cfd659b09e61613a69b9b3e86bce5d3b777c0a155dcde2ba6d61430c3117")),
        "eponine" => Some(pocket!("languages/portuguese_24l/embeddings/eponine.safetensors", 27729248, "ebdbb9cc9fb831e63417306873eb23ae9eca12bf274181427234c48a8b985d17")),
        "azelma" => Some(pocket!("languages/portuguese_24l/embeddings/azelma.safetensors", 28712288, "e38620a2adcccce23dc61f827a26b2fa2c5b813054823db663ed2e9020d059cc")),
        "anna" => Some(pocket!("languages/portuguese_24l/embeddings/anna.safetensors", 30481760, "ca4ca4a9f77b4b74315a4ea584792b03aed138af456d1b7dddcbd5d2c4cc4243")),
        "vera" => Some(pocket!("languages/portuguese_24l/embeddings/vera.safetensors", 26746208, "bf72dd5a85de2a23d51ef2b0541c4ff0ed09f87708ea92d7068ce5c84ac6aed5")),
        "charles" => Some(pocket!("languages/portuguese_24l/embeddings/charles.safetensors", 24780120, "9fe91a19e3695c89df60fe91d59bf6f4bcae5bb19b83871e7b5aeecb1f19054f")),
        "paul" => Some(pocket!("languages/portuguese_24l/embeddings/paul.safetensors", 27336032, "d7b917743ae8710bcbe8df8abda9b7bef9a1b86250b41866bd3b7a8653048597")),
        "george" => Some(pocket!("languages/portuguese_24l/embeddings/george.safetensors", 23600472, "1edd2433779cd4ec0f125864dad8a493f24059e3098ec07290440cc9da654a0a")),
        "mary" => Some(pocket!("languages/portuguese_24l/embeddings/mary.safetensors", 23797080, "7529e4df44432d1fd2ee62659d86bba2e8b536eacc9cada2ee3a68f1632e4d20")),
        "jane" => Some(pocket!("languages/portuguese_24l/embeddings/jane.safetensors", 29302112, "e31042faf099a246303aef0f10dc4a3b2ece3417a3afbdfbcbb2555fd3caed75")),
        "michael" => Some(pocket!("languages/portuguese_24l/embeddings/michael.safetensors", 28515680, "1d7f19070f39e643b09c670e13a0447714b12a6307de3df2ceaed4b1bc2806fb")),
        "eve" => Some(pocket!("languages/portuguese_24l/embeddings/eve.safetensors", 24583512, "7a48ddb121acae875cd2d12f525b5ed7e0b2244adc6bb5b1bd78fec9c401d73b")),
        "bill_boerst" => Some(pocket!("languages/portuguese_24l/embeddings/bill_boerst.safetensors", 26156376, "300e9190967911195c564b228e1445d2ac81e4e60a20c3c8b9db687c2c1a14c6")),
        "peter_yearsley" => Some(pocket!("languages/portuguese_24l/embeddings/peter_yearsley.safetensors", 14556464, "0c7f891458a42eae7de5520c547400f5c878c119ca06144be474bc2429c63ecc")),
        "stuart_bell" => Some(pocket!("languages/portuguese_24l/embeddings/stuart_bell.safetensors", 20258136, "6dddd3a29a53d48f7305dcc3e70c66fc6bd0c4d0c7fd739f045a5ca105b2fe57")),
        "caro_davy" => Some(pocket!("languages/portuguese_24l/embeddings/caro_davy.safetensors", 20258136, "06425f19a40c5546fb8e0e630e7f1165a11d90621815cab1b5b974b0eafe4ddf")),
        "giovanni" => Some(pocket!("languages/portuguese_24l/embeddings/giovanni.safetensors", 16522552, "fed44b26c70832e34861f6bbd76e24403a20f31f2d40adc00074b1c7ac24fd8d")),
        "lola" => Some(pocket!("languages/portuguese_24l/embeddings/lola.safetensors", 21831000, "7fe59d61a5e2eaff4fd6fc6b36c6496236da6277372985b1649582ba105c7ae9")),
        "juergen" => Some(pocket!("languages/portuguese_24l/embeddings/juergen.safetensors", 24386904, "37b0e4796c156595027435b266d064c7dbe8f531617345c85f7285d34839c885")),
        "daan" => Some(pocket!("languages/portuguese_24l/embeddings/daan.safetensors", 15539512, "88bebdf964a9dab0532d5069b66a7629355246e0194d26bac90a33c42e3776b1")),
        "estelle" => Some(pocket!("languages/portuguese_24l/embeddings/estelle.safetensors", 30285152, "8e42e3657a6292e3fc5c0a318e1cf151fcf084faa2b1148cab0975494f54bf65"))
    }
    SPANISH: ("pocket-tts:spanish", "xn", Synth::Pocket("base"), &["es"], 1) [
        pocket!("languages/spanish/tokenizer.json", 246610, "9ade09bbdc64ab2b59952b90773fa0890b780ece4fd5aef0d36a00c6ad5f0531"),
        pocket!("languages/spanish/model.safetensors", 219029196, "c4988ff376692f2ab1e85b17350755b08f16e49c0b5f0de8b271efa9abd71de7")
    ] {
        "lola" => Some(pocket!("languages/spanish/embeddings/lola.safetensors", 5457720, "967b8f08639345ff5ad1a912a5542fe421518c3f80b87d52078c6726348ab1e7")),
        "alba" => Some(pocket!("languages/spanish/embeddings/alba.safetensors", 6244152, "3054baa9d54a47667ff333a95f4d3ed9dc7d31ada1fe99cee334d2bb6f1a5029")),
        "marius" => Some(pocket!("languages/spanish/embeddings/marius.safetensors", 6244152, "9f5efb293cb02ffe40e8ae8e54633a30c5cc00dd67081d0031d4358131c48b1e")),
        "javert" => Some(pocket!("languages/spanish/embeddings/javert.safetensors", 6145848, "0022eeb8632f0124df59701fcf76e394f1f50c83a5926044264639a46869fb2f")),
        "jean" => Some(pocket!("languages/spanish/embeddings/jean.safetensors", 6096696, "c270fba24d7e5db822b90fe48a3f726fdd5addad6c76a48d7b0d83a8b21a2775")),
        "fantine" => Some(pocket!("languages/spanish/embeddings/fantine.safetensors", 6440760, "3156e3afa0457d0ab3f7440b9eb59bc3c41b19392652e6dca402367e2a7b6f79")),
        "cosette" => Some(pocket!("languages/spanish/embeddings/cosette.safetensors", 6244152, "fa18b3a0d9b99dab8f978cb9dc29001b498062da3a4bb863bd92bd867ca4eb13")),
        "eponine" => Some(pocket!("languages/spanish/embeddings/eponine.safetensors", 6932280, "be444e3b6fb51e70d8cb8df09c8e3905e3f3c1006fb139532f2b67d1bbc5774c")),
        "azelma" => Some(pocket!("languages/spanish/embeddings/azelma.safetensors", 7178040, "acd979cb34fc704a50c57abb222adca6cd99e524e1385e8ebe4b3ad607efd5cd")),
        "anna" => Some(pocket!("languages/spanish/embeddings/anna.safetensors", 7620408, "1a8b159d01e983321c8be53b9acfcf66fe069ac9b03e5432043972ebc8bd36f3")),
        "vera" => Some(pocket!("languages/spanish/embeddings/vera.safetensors", 6686520, "5c6000c09ee493cd14d84051c5e6f09ce0afd5907d9b79ff840d00636c335a56")),
        "charles" => Some(pocket!("languages/spanish/embeddings/charles.safetensors", 6195000, "e3571dae96c2a1fdac148a1c474ae48f4b1fcd696dabbaa753d64514c294ef3c")),
        "paul" => Some(pocket!("languages/spanish/embeddings/paul.safetensors", 6833976, "f12174f23762f26ca8808bc438273c709d851cffebf3338ee1c7361233f881f1")),
        "george" => Some(pocket!("languages/spanish/embeddings/george.safetensors", 5900088, "8b5557373a1089c736b417871d64562b113a71d132b0b831c98cf4f0a391f4ce")),
        "mary" => Some(pocket!("languages/spanish/embeddings/mary.safetensors", 5949240, "b2175122cc79a6e54ff0b347bf6f942f59e6d50c20d8e60ad0baa708e030164f")),
        "jane" => Some(pocket!("languages/spanish/embeddings/jane.safetensors", 7325496, "a1f1c36c155e84da0bce58d635128059413e618324d47f9679aa012d8bdeb9a0")),
        "michael" => Some(pocket!("languages/spanish/embeddings/michael.safetensors", 7128888, "3512b08d2594526394297c018ecf5cd78995adbae15160b71ce6f1cc2f75642a")),
        "eve" => Some(pocket!("languages/spanish/embeddings/eve.safetensors", 6145848, "034a2fb66ce02cb19a246f64d0f5a1c4a3a04688b067fa6ba3c7e61b5c15dab0")),
        "bill_boerst" => Some(pocket!("languages/spanish/embeddings/bill_boerst.safetensors", 6539064, "c31f843c7ed974e16d13a2a6af5936db04b3088557b5d6d539248a4828c1c792")),
        "peter_yearsley" => Some(pocket!("languages/spanish/embeddings/peter_yearsley.safetensors", 3639088, "7520b713d83595c2f7492d46562c7b03721befef81848c0c002b565c575a0d5c")),
        "stuart_bell" => Some(pocket!("languages/spanish/embeddings/stuart_bell.safetensors", 5064504, "ad7aa629e9be2f9b8f09abb1ce48cf3468f625b048ca7fd3e2204db04926507b")),
        "caro_davy" => Some(pocket!("languages/spanish/embeddings/caro_davy.safetensors", 5064504, "902c51bc924990679b291ada1f1d8062e1d99de99611070012edcffba20b9500")),
        "giovanni" => Some(pocket!("languages/spanish/embeddings/giovanni.safetensors", 4130608, "3f4b9e1779eeb65311494e6571a024725d8e2027ebd43b4dc924c11f347b86be")),
        "juergen" => Some(pocket!("languages/spanish/embeddings/juergen.safetensors", 6096696, "40926ec1cd6db38e8d0f259e2ec5315c4a8772341e15433979b6f68a4e4df06b")),
        "rafael" => Some(pocket!("languages/spanish/embeddings/rafael.safetensors", 6244152, "4d0d36bf3dd337ebd1eb45e048b6a1a7e33d3544a2ad187f5854503c5d567073")),
        "daan" => Some(pocket!("languages/spanish/embeddings/daan.safetensors", 3884848, "230535e6bd094a3c13fac333642f6b9369512443fb3b8b646c8925f1ca920547")),
        "estelle" => Some(pocket!("languages/spanish/embeddings/estelle.safetensors", 7571256, "ea11513a9654bc2fdd460328eb54ae4de389eb192744e9e5ca06fd3d2c4832cf"))
    }
    SPANISH_24L: ("pocket-tts:spanish_24l", "xn", Synth::Pocket("deep"), &["es"], 3) [
        pocket!("languages/spanish/tokenizer.json", 246610, "9ade09bbdc64ab2b59952b90773fa0890b780ece4fd5aef0d36a00c6ad5f0531"),
        pocket!("languages/spanish_24l/model.safetensors", 672178676, "0e9dcb4dbd3da8a2bd3570e9bd3aeb4f3588164fe357fb19980472457863818f")
    ] {
        "lola" => Some(pocket!("languages/spanish_24l/embeddings/lola.safetensors", 21831000, "3faac2398fb97f01c11af3ce45023063b0aa30b7b5569ab724fe57b87f46e43a")),
        "alba" => Some(pocket!("languages/spanish_24l/embeddings/alba.safetensors", 24976728, "ce62b3f44f1b910086ef251c0cefd02e6b76ce923953e17317d39eb15e2b408f")),
        "marius" => Some(pocket!("languages/spanish_24l/embeddings/marius.safetensors", 24976728, "0603af0ff5a587ba40e0e6c83a94a4459433ccc771f718e6185e6093d2ff2494")),
        "javert" => Some(pocket!("languages/spanish_24l/embeddings/javert.safetensors", 24583512, "eb9adb7233aec33740798a0012940397e0a9313d460ec35dde081b7a5d52ccd2")),
        "jean" => Some(pocket!("languages/spanish_24l/embeddings/jean.safetensors", 24386904, "0fedf693d1b75d4c169e130e8d50015871d74d1674e2f59d991d5acb36c99795")),
        "fantine" => Some(pocket!("languages/spanish_24l/embeddings/fantine.safetensors", 25763160, "58f192c57cc0ad93954b88e7e11b31b2c4c03670ab94642e1fa7615047e35265")),
        "cosette" => Some(pocket!("languages/spanish_24l/embeddings/cosette.safetensors", 24976728, "bf91e6f795f500c13e6ab015927977f9626a8ef145bae94d162a0f95d2c2c011")),
        "eponine" => Some(pocket!("languages/spanish_24l/embeddings/eponine.safetensors", 27729248, "f98af6e1a0490836fade4625bc29fbf88f078f7af91722e8933f2ed80bb3ec90")),
        "azelma" => Some(pocket!("languages/spanish_24l/embeddings/azelma.safetensors", 28712288, "d97b58cc878e50151aab8bcd5b22c0307026fb581764e5eb9ce4fa6e8e4a172c")),
        "anna" => Some(pocket!("languages/spanish_24l/embeddings/anna.safetensors", 30481760, "864dec4db627f76d3883563d148d32bc0c1002eda291adb0f3b77f6e35b820d3")),
        "vera" => Some(pocket!("languages/spanish_24l/embeddings/vera.safetensors", 26746208, "4e5b07e1ab9d5de485e70ec29d455f0616d1df9c6045749a95fc42ce8481a6cc")),
        "charles" => Some(pocket!("languages/spanish_24l/embeddings/charles.safetensors", 24780120, "407cd860b6353ac866c8330cbaaa8e7f4c26db13aaca7461bbed0b0eb772da26")),
        "paul" => Some(pocket!("languages/spanish_24l/embeddings/paul.safetensors", 27336032, "2d97df735569469902f65e5975dc495b0ac6ef1e5007f802f437e5cdbd27e1d8")),
        "george" => Some(pocket!("languages/spanish_24l/embeddings/george.safetensors", 23600472, "9b4051033560098bab6ebde75269822e74d719a456502e5c62f2b7216480e3b9")),
        "mary" => Some(pocket!("languages/spanish_24l/embeddings/mary.safetensors", 23797080, "0e98ca5e68ca1158139f3e50b1b7422c6dab484d5a2518185097b0f48724e7c4")),
        "jane" => Some(pocket!("languages/spanish_24l/embeddings/jane.safetensors", 29302112, "528688225d15a16b8e2f225176b8a43066490a708acb03a0f35a80f946f72b54")),
        "michael" => Some(pocket!("languages/spanish_24l/embeddings/michael.safetensors", 28515680, "59deb06cb38fbb79ad7b50f066376bfae9a5775417fada7404150a49f59f63a2")),
        "eve" => Some(pocket!("languages/spanish_24l/embeddings/eve.safetensors", 24583512, "4f10a1c05a38016ace3a370d14498588ab057b7289f19fedd3d62c29b2524244")),
        "bill_boerst" => Some(pocket!("languages/spanish_24l/embeddings/bill_boerst.safetensors", 26156376, "252e6e6c8f14b836461f1b51175617adfa9dd10105505da8f19158fdbb4d0ca5")),
        "peter_yearsley" => Some(pocket!("languages/spanish_24l/embeddings/peter_yearsley.safetensors", 14556464, "fdb84739052c30587173cfec816d497add3c3e2e0e46c287bf4b3bc3d9658a9e")),
        "stuart_bell" => Some(pocket!("languages/spanish_24l/embeddings/stuart_bell.safetensors", 20258136, "a287d14b01da53bd8fea5cb2c7347b882f651d67f86c3433d747b8be5d95fe14")),
        "caro_davy" => Some(pocket!("languages/spanish_24l/embeddings/caro_davy.safetensors", 20258136, "6773d73df87b009593f8772d87c1cfd930fcd240ae708195819cb7f95459aed1")),
        "giovanni" => Some(pocket!("languages/spanish_24l/embeddings/giovanni.safetensors", 16522552, "fce4e86368684a36431011799ce99e21b38f21409c376e6ac67b23b6685cb874")),
        "juergen" => Some(pocket!("languages/spanish_24l/embeddings/juergen.safetensors", 24386904, "4e6f17c5aca609fed7004519fb3f5bad3b47bab6f9b2208ef811eb4901e9ceb5")),
        "rafael" => Some(pocket!("languages/spanish_24l/embeddings/rafael.safetensors", 24976728, "78d9acf5da0c74f519c16c67ce4bdf4537a288e0ec12f3693677ec1651a71f72")),
        "daan" => Some(pocket!("languages/spanish_24l/embeddings/daan.safetensors", 15539512, "60b31c70d7726fa2c1eb9149fdeb2dda8c7d3c7154dfa7f7f32fe8f1988d1862")),
        "estelle" => Some(pocket!("languages/spanish_24l/embeddings/estelle.safetensors", 30285152, "8d231ad63a63c1a184046fd1e2547d02000dd501d9541bc6ea54bfb5c7d4bc89"))
    }
    PHONON: ("phonon:31m-en", "xn", Synth::Phonon, &["en"], 1) [
        phonon!("config.json", 2851, "7062ea376e6b158543c8abec8e5af67df171c49ad70eb7e2a0fb25c16f265e06"),
        phonon!("tokenizer.json", 277967, "691a00068fa7b989f2f3e5ae5daa2d1a5bb319f2d5360deafcfb19a8bb6e7936"),
        phonon!("model.safetensors", 102823920, "8a04cf833cfe69b67c2ec968b2d31244655b9accc84ade9c0ebcc176f2074607")
    ] {
        "Zoey" => Some(speaker!("voices/NbpkqMVS3CJeq2j8.safetensors", 256136, "97c7f8c253413574406ab80dd23f49c3ebb2517163b00a9bf86b9c4cf43e7e23")),
        "Juniper" => Some(speaker!("voices/NIWIOv5vTi5eRMj8.safetensors", 256136, "444378eb06b7c492b86e8fc7d13e4db1a3c0cf3e68891a960bf6f0a41a13ef35")),
        "Everly" => Some(speaker!("voices/vjFyp2BcCyTlUmYb.safetensors", 256136, "958ea94da14f46dd48c7f64adac11ed2ad2aa45f7ccd165dfebab5272664402e")),
        "Harper" => Some(speaker!("voices/4SZHfMpw-p46Ywgs.safetensors", 256136, "6b3da6e2d796a20c51af892c482bd6509fb88267a221aff83c870843dee2a123")),
        "Hadley" => Some(speaker!("voices/bXwrkHhURL1VFJdG.safetensors", 256136, "a879938aa9a2df0a8220bdadef88137929f71e887bd91e7db205bd5fa11661d2")),
        "Delia" => Some(speaker!("voices/nGzMHMPAWGaJFHOo.safetensors", 256136, "a0c3dcb91b2247eca56536be9ae8e8becc1c807b1136c5fe101552d6a155b24a")),
        "Easton" => Some(speaker!("voices/LMDIYE0Oa377Qh6Z.safetensors", 256136, "45c582673cb20edb04ddcca2b5a8865ddfb0a82599efadb269021e87d20fbdd4")),
        "Micah" => Some(speaker!("voices/40QrMVgAxFiUnP9f.safetensors", 256136, "0de1098d1051686a138d068e83ff09deb5053328bc74ec9541a1fdb90bfc24da")),
        "Trevor" => Some(speaker!("voices/0zLApsZfVLLNaEGl.safetensors", 256136, "dc1341c8937af5534e6bbcc5c0fc5e7c10312229b59061228074f93683fe2261")),
        "Russell" => Some(speaker!("voices/_6Aslh2DxfmnRLmP.safetensors", 256136, "beae9e4030efce0a935fcb0f807dc0784d598bcaa87ad4aacb047436b1eaa411")),
        "Preston" => Some(speaker!("voices/qIxlZ7Ei8KvWlyQH.safetensors", 256136, "6e04b84d3ae8751b22bca0a4f63936f9cb648f4f2182b2d0788071ea1c0b68a1")),
        "Miles" => Some(speaker!("voices/d9XCyhjo4JhkHF1d.safetensors", 256136, "eab20e4f159b48cfbc01b1885804e24f681f80e7a64f909182763a4e3361bee8")),
        "Maeve" => Some(speaker!("voices/6PWnV0Nq4wu7RVBT.safetensors", 256136, "56494ee67d533ad227ff0dfd0b1c13ff5aa91f1ad6e596e66c2986ba3005e844")),
        "Freya" => Some(speaker!("voices/GgfEkEJtxZR7gnpy.safetensors", 256136, "eb3cd47418349e618408c16bea7153988b3ad04b41a6033039dd474a9a4dcd23")),
        "Pippa" => Some(speaker!("voices/uem82D50GRv2Dwma.safetensors", 256136, "d41a8f01d6e33450f1ce062d332914da10beee99e585dab531750706f187c48a")),
        "Elodie-Rose" => Some(speaker!("voices/y9bQqIDnyxwqK01t.safetensors", 256136, "21eade9d83b2e66b9364e1b6cd999a3a6704c000a71f27f34e05ace5cdfd58bb")),
        "Imogen" => Some(speaker!("voices/gDT1nz7Ie36ZhL-C.safetensors", 256136, "1980ab3c35fa98a25b5f3b5e643fd852e14ca8a12a4a26b06aaf1abf2a8c68b1")),
        "Lottie" => Some(speaker!("voices/m9MxpY6IUGXtWp76.safetensors", 256136, "a906ebf17e43fded12b3d6bd077abb2df33bc86eff51c1beeb82e5d416527db3")),
        "Alfie" => Some(speaker!("voices/X6NceqF285Gr04gb.safetensors", 256136, "4de75497fff3030168e8aa6dca23ffeb332b1bc8c25d0bf3507ceadac953ae9c")),
        "Hugh" => Some(speaker!("voices/YyKcxPG7iIgS3jsK.safetensors", 256136, "3169d74b47a54d1eb15e4c243f56393abe9fe90c7e1c308ecf96ee67618b152a")),
        "Edwin" => Some(speaker!("voices/zUCxzrOrugTSis03.safetensors", 256136, "ff1d0735b8b45710462b1d1f846da040f970c6eb62c7c2f36dbfb8e5bde74f1e")),
        "Spencer" => Some(speaker!("voices/JOW0vchyswkQUMDS.safetensors", 256136, "cc9ac1107b0ffce282374a19beb7bfa95847724e6b7afbac991b4ae4277d5e6d")),
        "Toby" => Some(speaker!("voices/dME3IWyZBvmh1n1q.safetensors", 256136, "09ab315c7f4b72b4d71e66cb756184cedfb1f14d222d096e115bf95bfe7b29dc")),
        "Teddy" => Some(speaker!("voices/Zn7g6NxLqXlJb7Qi.safetensors", 256136, "baea0ea9506f3237a5ebfc61afb7c72dbd189c5603b199ef42fbb00dbda379e0")),
        "Bryony" => Some(speaker!("voices/gfP44RlHwr2kEwk7.safetensors", 256136, "bcc207a73b7885e45b49ab633d3377a10158292e3a7cef9cd6764ad107f1cb9b")),
        "Captain Silas Blackwater" => Some(speaker!("voices/xPDpsV3F592srkjA.safetensors", 256136, "a09f615b0084980ebc4076d71550bf73ccd8d4df076bbbee4a9beb523a1379d9")),
        "Morwenna of the Deep" => Some(speaker!("voices/nOykTmcH9ydsGGIc.safetensors", 256136, "2ff2db91e70648623df8d42c0dcd7c336b2f14cb4362d602a20f292a4d862154")),
        "Old Mortlake" => Some(speaker!("voices/lX3LavMNdlIbgEHH.safetensors", 256136, "d3f9429205e5906dcd3c78edaf7c9d5148c7e389e34c82c86f72f154adb5d923")),
        "Azgorath" => Some(speaker!("voices/dGyGDKo2osj7h3s7.safetensors", 256136, "83900e020c14946426614c6553c5a138ba6277e1aaa69832223bd0f0f8b73893")),
        "Fennick the Young Elf" => Some(speaker!("voices/cXoIXJ2llS8S0WOW.safetensors", 256136, "a05944e4c69d61d10d66f689175ba0b081930df2d77b22f04d00ac40d3d69ecb")),
        "The Thing Under the Stairs" => Some(speaker!("voices/GXaSqMEmOg12OIYb.safetensors", 256136, "bfa37bac98aefbb9de80f792c47d01a0f9e3b94e73776169040c249c8b722759")),
        "Vyrmathrax the Ancient" => Some(speaker!("voices/xO8xQo3BrB8FuI6J.safetensors", 256136, "63ab4b15427844a804480a1603774262e8903dee33cb279e2749860dbfaedd10")),
        "Grub the Ogre" => Some(speaker!("voices/cYtsRSxV5q9IMehn.safetensors", 256136, "b30fa847686ec1eb6be8c5bea4b6a5c5076ea66c3ff053cf98210a155d8aad1e")),
        "Master Aldric" => Some(speaker!("voices/gSgG5Tor0GPEnqzC.safetensors", 256136, "a83430cc022b85c83753f859f9e44f406651646dab994fced8ef7a9a88005971")),
        "The Snow Queen" => Some(speaker!("voices/NIWoEurJHMJjyUTe.safetensors", 256136, "bc8a8fcb95bb4f32d2d4376aa69d81b186b3ba2f8e9b6cb6a403b2b194590e85")),
        "Sir Bramwell" => Some(speaker!("voices/y2eiKxtQo2B67deU.safetensors", 256136, "b3cea6789aeb58822af16ba08c4e5105d7febb840dcb67b47f426c19d1a8f209")),
        "Fairy Godmother" => Some(speaker!("voices/QXNr0SvkukLB4wPq.safetensors", 256136, "f390c09f5e279c0f2171995a534b92f5ca5c83443906879da68fc27445f89d89"))
    }
    MMS: ("mms-tts:eng", "onnxruntime", Synth::Mms, &["en"], 2) [
        mms!("onnx/model.onnx", 114258806, "cbfd1e634a7bd1fce6690176ab3bfdb2aeb3b3ed756591f85f654a6669cadd3d"),
        mms!("vocab.json", 413, "304f7e71c40d601f9b89d81904609512eebe96b2a941f0a251fc0c9f397bcc45")
    ] {
        "eng" => None
    }
    SUPERTONIC: ("supertonic:3", "onnxruntime", Synth::Supertonic, &onnx::SUPERTONIC_LANGUAGES, 3) [
        supertonic!("onnx/duration_predictor.onnx", 3700147, "c3eb91414d5ff8a7a239b7fe9e34e7e2bf8a8140d8375ffb14718b1c639325db"),
        supertonic!("onnx/text_encoder.onnx", 36416150, "c7befd5ea8c3119769e8a6c1486c4edc6a3bc8365c67621c881bbb774b9902ff"),
        supertonic!("onnx/vector_estimator.onnx", 256534781, "883ac868ea0275ef0e991524dc64f16b3c0376efd7c320af6b53f5b780d7c61c"),
        supertonic!("onnx/vocoder.onnx", 101424195, "085de76dd8e8d5836d6ca66826601f615939218f90e519f70ee8a36ed2a4c4ba"),
        supertonic!("onnx/unicode_indexer.json", 277676, "9bf7346e43883a81f8645c81224f786d43c5b57f3641f6e7671a7d6c493cb24f")
    ] {
        "M1" => Some(supertonic!("voice_styles/M1.json", 291748, "e35604687f5d23694b8e91593a93eec0e4eca6c0b02bb8ed69139ab2ea6b0a5b")),
        "M2" => Some(supertonic!("voice_styles/M2.json", 292055, "b76cbf62bac707c710cf0ae5aba5e31eea1a6339a9734bfae33ab98499534a50")),
        "M3" => Some(supertonic!("voice_styles/M3.json", 290198, "ea1ac35ccb91b0d7ecad533a2fbd0eec10c91513d8951e3b25fbba99954e159b")),
        "M4" => Some(supertonic!("voice_styles/M4.json", 291522, "ca8eefad4fcd989c9379032ff3e50738adc547eeb5e221b82593a6d7b3bac303")),
        "M5" => Some(supertonic!("voice_styles/M5.json", 291469, "dd22b92740314321f8ae11c5e87f8dd60d060f15dd3a632b5adf77f471f77af2")),
        "F1" => Some(supertonic!("voice_styles/F1.json", 292046, "bbdec6ee00231c2c742ad05483df5334cab3b52fda3ba38e6a07059c4563dbc2")),
        "F2" => Some(supertonic!("voice_styles/F2.json", 292423, "7c722c6a72707b1a77f035d67f0d1351ba187738e06f7683e8c72b1df3477fc6")),
        "F3" => Some(supertonic!("voice_styles/F3.json", 290794, "12f6ef2573baa2defa1128069cb59f203e3ab67c92af77b42df8a0e3a2f7c6ab")),
        "F4" => Some(supertonic!("voice_styles/F4.json", 291808, "c2fa764c1225a76dfc3e2c73e8aa4f70d9ee48793860eb34c295fff01c2e032b")),
        "F5" => Some(supertonic!("voice_styles/F5.json", 291479, "45966e73316415626cf41a7d1c6f3b4c70dbc1ba2bee5c1978ef0ce33244fc8d"))
    }
    KOKORO: ("kokoro:82m", "onnxruntime", Synth::Kokoro, &["en"], 2) [
        kokoro!("onnx/model.onnx", 325532232, "8fbea51ea711f2af382e88c833d9e288c6dc82ce5e98421ea61c058ce21a34cb"),
        kokoro!("tokenizer.json", 3497, "77a02c8e164413299b4b4c403b14f8e0e1c1b727db4d46a09d6327b861060a34")
    ] {
        "af_heart" => Some(kokoro!("voices/af_heart.bin", 522240, "d583ccff3cdca2f7fae535cb998ac07e9fcb90f09737b9a41fa2734ec44a8f0b")),
        "af_alloy" => Some(kokoro!("voices/af_alloy.bin", 522240, "c4a6b876047fd7fb472edf4ebd63cfac7c3b958a7cae7c106e8f038ca6308c45")); &["en"],
        "af_aoede" => Some(kokoro!("voices/af_aoede.bin", 522240, "4a004c33430762e2461eedb2013fad808ef4ab3121f5300f554476caf58d8361")); &["en"],
        "af_bella" => Some(kokoro!("voices/af_bella.bin", 522240, "f69d836209b78eb8c66e75e3cda491e26ea838a3674257e9d4e5703cbaf55c8b")); &["en"],
        "af_jessica" => Some(kokoro!("voices/af_jessica.bin", 522240, "a240a5e3c15b43563d6e923bdca8ef5613a23471d9b77653694012435df23bd8")); &["en"],
        "af_kore" => Some(kokoro!("voices/af_kore.bin", 522240, "9be5221b6a941c04b561959b8ff0b06e809444dcc4ab7e75a7b23606f691819e")); &["en"],
        "af_nicole" => Some(kokoro!("voices/af_nicole.bin", 522240, "cd2191ab31b914ed7b318416b0e4440fdf392ddad9106a060819aa600a64f59a")); &["en"],
        "af_nova" => Some(kokoro!("voices/af_nova.bin", 522240, "18778272caa0d0eebaea251c35fd635f038434f9eee5e691d02a174bd328414f")); &["en"],
        "af_river" => Some(kokoro!("voices/af_river.bin", 522240, "00a2bcf82b1d86e8f19902ede58c65ccf6c0e43b44b7d74fad54e5d8933c9c30")); &["en"],
        "af_sarah" => Some(kokoro!("voices/af_sarah.bin", 522240, "4409fbc125afabacc615d94db5398d847006a737b0247d6892b7a9a0007a2f0a")); &["en"],
        "af_sky" => Some(kokoro!("voices/af_sky.bin", 522240, "4435255c9744f3f31659e0d714ab7689bf65d9e77ec1cce060f083912614f0b9")); &["en"],
        "am_adam" => Some(kokoro!("voices/am_adam.bin", 522240, "162b035ed91cfc48b6046982184c645f72edcdd1b82843347f605d7bf7b15716")); &["en"],
        "am_echo" => Some(kokoro!("voices/am_echo.bin", 522240, "3968b92c3c4cd1c4416dbded36c13eaa388a90d5788d02a13e4d781f5f8cf3c3")); &["en"],
        "am_eric" => Some(kokoro!("voices/am_eric.bin", 522240, "e8b5be17edd1e3636901ce7598baafe2dc8dd8ff707a0c23bf9e461add7e2832")); &["en"],
        "am_fenrir" => Some(kokoro!("voices/am_fenrir.bin", 522240, "c27989f741f7ee34d273a39d8a595cc0837d35f5ced9a29b7cc162614616df43")); &["en"],
        "am_liam" => Some(kokoro!("voices/am_liam.bin", 522240, "52403be32fd047c6a44517cb0bcd6b134f2a18baa73e70ef41651e0eab921ade")); &["en"],
        "am_michael" => Some(kokoro!("voices/am_michael.bin", 522240, "1d1f21dd8da39c30705cd4c75d039d265e9bc4a2a93ed09bc9e1b1225eb95ba1")); &["en"],
        "am_onyx" => Some(kokoro!("voices/am_onyx.bin", 522240, "da5d135b424164916d75a68ffb4c2abce3d7d5ccc82dd1ee6cf447ce286145e6")); &["en"],
        "am_puck" => Some(kokoro!("voices/am_puck.bin", 522240, "fcf73c989033e9233e0b98713eca600c8c74dcc1614b37009d5450ff4a2274a0")); &["en"],
        "am_santa" => Some(kokoro!("voices/am_santa.bin", 522240, "61150cf726ab6c5ed7a99f90a304f91f5a72c00c592e89ec94e5df11c319227a")); &["en"],
        "bf_alice" => Some(kokoro!("voices/bf_alice.bin", 522240, "08afa6ba24da61ea5e8efa139e5aadc938d83f0a6da5a900adaf763ac1da5573")); &["en"],
        "bf_emma" => Some(kokoro!("voices/bf_emma.bin", 522240, "669fe0647f9dd04fcab92f1439a40eeb4c8b4ab1f82e4996fe3d918ce4a63b73")); &["en"],
        "bf_isabella" => Some(kokoro!("voices/bf_isabella.bin", 522240, "3754352c4aaa46d17f27654ab7518d65b62ad6163a0f55a5f4330c2da2c4e94f")); &["en"],
        "bf_lily" => Some(kokoro!("voices/bf_lily.bin", 522240, "5e0ee32ebe64a467124976b14e69590746f1c4ce41a12b587a50c862edfea335")); &["en"],
        "bm_daniel" => Some(kokoro!("voices/bm_daniel.bin", 522240, "6b3194bbceffb746733cbc22c8f593dd44e401a71d53895a2dca891bc595a1e8")); &["en"],
        "bm_fable" => Some(kokoro!("voices/bm_fable.bin", 522240, "f889083196807b4adb15e9204252165f503b8d33d3982e681c52443c49d798f1")); &["en"],
        "bm_george" => Some(kokoro!("voices/bm_george.bin", 522240, "c4b235a4c1f2cd3b939fed08b899ce9385638b763f7b73a59616c4fc9bd6c9bc")); &["en"],
        "bm_lewis" => Some(kokoro!("voices/bm_lewis.bin", 522240, "b8f671cef828c30e66fdf0b0756a76bba58f6bb3398cbbf27058642acbcedb97")); &["en"],
        "ef_dora" => Some(kokoro!("voices/ef_dora.bin", 522240, "f66ec66bd295acb18372e37008533a9a3228483ccd294e7538d5d9294ac9a532")); &["es"],
        "em_alex" => Some(kokoro!("voices/em_alex.bin", 522240, "27809e9eafdcbcfff90a3016c697568676531de2a2c39cee29c96c7bd6b83e95")); &["es"],
        "em_santa" => Some(kokoro!("voices/em_santa.bin", 522240, "ad43b774e1ca24d05c6161297d8aeb770ac3d29bb95daf516727af5f7d543683")); &["es"],
        "ff_siwis" => Some(kokoro!("voices/ff_siwis.bin", 522240, "a35f5675ad08948e326ae75fd0ea16ba5d0042e4f76b5f3d1df77d0a48c54861")); &["fr"],
        "hf_alpha" => Some(kokoro!("voices/hf_alpha.bin", 522240, "040be6a4425411cc01fda5fd06693c76bfa78572632852bc8cda9c99232ffb56")); &["hi"],
        "hf_beta" => Some(kokoro!("voices/hf_beta.bin", 522240, "cd83ae0bb9b2e4e4fb92b4973bd8d1822ca0036d3c498bf4fc89aa8e33917cc7")); &["hi"],
        "hm_omega" => Some(kokoro!("voices/hm_omega.bin", 522240, "b02d9222d9ed00ce26b302173a862c2c93f96cc40b5c422b8d14910b9ff34137")); &["hi"],
        "hm_psi" => Some(kokoro!("voices/hm_psi.bin", 522240, "644daf88ba8aeb7bd08950bbdcd4453bb280864e49dc4df93fabc6be32e03f37")); &["hi"],
        "if_sara" => Some(kokoro!("voices/if_sara.bin", 522240, "409b69248798fcdc2542330c76953d230710f19b057e59cb82fdc3c4cf71265c")); &["it"],
        "im_nicola" => Some(kokoro!("voices/im_nicola.bin", 522240, "bc578e510d52a96d6940d46f12e96d7b3df00905dbea075113226d100e6e1ab0")); &["it"],
        "jf_alpha" => Some(kokoro!("voices/jf_alpha.bin", 522240, "56b479360aad9f367aeb8cef908f9201cf48b4555e488c5f4590c9dfcd978bb6")); &["ja"],
        "jf_gongitsune" => Some(kokoro!("voices/jf_gongitsune.bin", 522240, "0f1181f3772d27b7c12aaf4bcd71e31b186c4146e330d074a3dc64ee392af396")); &["ja"],
        "jf_nezumi" => Some(kokoro!("voices/jf_nezumi.bin", 522240, "13cb71eebb0b48739d444558322aa35a8c9a489b80e1e631f14d2e6aea93026b")); &["ja"],
        "jf_tebukuro" => Some(kokoro!("voices/jf_tebukuro.bin", 522240, "29c6c0561b4288d59639677bebe7533c919743d5ea68d0d2ae992644beea6696")); &["ja"],
        "jm_kumo" => Some(kokoro!("voices/jm_kumo.bin", 522240, "09e959d239724c734d65661f06f14cdabcddfd476bfaaad905a937099ae9e64f")); &["ja"],
        "pf_dora" => Some(kokoro!("voices/pf_dora.bin", 522240, "3da7b5b2d91847ebf5646f57631af6ececae3c29a89cd300f06edf9aa6cfe9ee")); &["pt"],
        "pm_alex" => Some(kokoro!("voices/pm_alex.bin", 522240, "0175c753f59c54e7fd5a995bedef0c5ff2fb67e0043dd3dcb2ae74ec2acbeb2a")); &["pt"],
        "pm_santa" => Some(kokoro!("voices/pm_santa.bin", 522240, "8b012db3185778afe2e45a62cbad69db73021774fe68dda634bcc748a982eede")); &["pt"],
        "zf_xiaobei" => Some(kokoro!("voices/zf_xiaobei.bin", 522240, "5dde6e1c9c4f12c8b327bc29c0cee361a23b52b952c04636858ba637ec66e640")); &["zh"],
        "zf_xiaoni" => Some(kokoro!("voices/zf_xiaoni.bin", 522240, "08892b62a39af0a615cd0581238db7e19e44c578e8fa0bfd0e586e93327d9cba")); &["zh"],
        "zf_xiaoxiao" => Some(kokoro!("voices/zf_xiaoxiao.bin", 522240, "03adb5d5e3ddd88b047954e974e651cb0a4b524c985057e5d872e962c7be1169")); &["zh"],
        "zf_xiaoyi" => Some(kokoro!("voices/zf_xiaoyi.bin", 522240, "bc1555c5c486099196ac254bae5e0bb543c121952a3092f50b7d8724f1bc36b3")); &["zh"],
        "zm_yunjian" => Some(kokoro!("voices/zm_yunjian.bin", 522240, "de48a00bdbf3649f07162269a2b6e0513604389bfac8a2e6c75cb34b323ad6fa")); &["zh"],
        "zm_yunxi" => Some(kokoro!("voices/zm_yunxi.bin", 522240, "7243892fb4e560d47014090ddf010f8b8b790f3c6b029ff82b2ac06aa4e27c8b")); &["zh"],
        "zm_yunxia" => Some(kokoro!("voices/zm_yunxia.bin", 522240, "6b2b8fc15b3df19a368daebe5c581c7fabf433ee5b8a17ffd6b3d723cff8936d")); &["zh"],
        "zm_yunyang" => Some(kokoro!("voices/zm_yunyang.bin", 522240, "261e2c89470534dbbcb8fd98b8fdc495ec94063d9bb6c8277f7be43cccba3f42")); &["zh"]
    }
    MINI_0_8: ("kitten-tts:mini-0.8", "onnxruntime", Synth::Kitten, &["en"], 2) [
        mini_0_8!("kitten_tts_mini_v0_8.onnx", 78268016, "0f5bbae4fc4800c98dbc544a87ecfa79510de2fb8222db30d12e5bfe9177df91"),
        mini_0_8!("config.json", 470, "6b160bc9b19e24ecb21e84bc14f8a7da21fdf47ec72d42450bc5cf514b61804a"),
        mini_0_8!("voices.npz", 3278902, "40ad2638952b77b7b2f30127e2608e169fc69dd256b53bd8aaa3409a33193c42"),
        english!("phondata", 554740, "a0b643b155cb6b12628d9e7865b57d9fca0d35844614f2594a5e009c80c80bb4"),
        english!("phonindex", 43316, "384e5fa6f714ba5356c58008249b78699c31c1ad044b243068d263fb806b7d73"),
        english!("phontab", 58652, "1b40690667e1e9aa1ba5e5234773c799e7e72ea751426e5150423d53c3f24fa2"),
        english!("intonations", 2312, "031a105bf6bb2ebcd73a2c579ccfb42469b27266db0078af65ae298fd3588b21"),
        english!("en_dict", 168204, "1053f74a34af38abb6fbd64b7838dacbc655a687c48ce1bb663d364a127b05de"),
        english!("lang/gmw/en", 140, "4605d5330801de3641c6e366d15f129ea1f5ffbce8722642aba01ace07ab9c83"),
        english!("lang/gmw/en-US", 257, "41534c2a22df5dd4f1052ff9e1a33a3ea7bff5a26b5c02bdad5ba8ddb7524704")
    ] {
        "Bruno" => None,
        "Bella" => None,
        "Jasper" => None,
        "Luna" => None,
        "Rosie" => None,
        "Hugo" => None,
        "Kiki" => None,
        "Leo" => None
    }
    MICRO_0_8: ("kitten-tts:micro-0.8", "onnxruntime", Synth::Kitten, &["en"], 2) [
        micro_0_8!("kitten_tts_micro_v0_8.onnx", 41384970, "95481626fee1ba70ce683e69c534fc7cb38433c46ce42d3abbeafb4b9f1a4123"),
        micro_0_8!("config.json", 473, "1f0bd2208348f9211cb0da64fcd1536eb28228571cc6b09e767eb6e203a0a532"),
        micro_0_8!("voices.npz", 3278902, "112710c1be8ad0e967c190fb0fd95cbe5848ec4791b93209f20b28b7da20dac1"),
        english!("phondata", 554740, "a0b643b155cb6b12628d9e7865b57d9fca0d35844614f2594a5e009c80c80bb4"),
        english!("phonindex", 43316, "384e5fa6f714ba5356c58008249b78699c31c1ad044b243068d263fb806b7d73"),
        english!("phontab", 58652, "1b40690667e1e9aa1ba5e5234773c799e7e72ea751426e5150423d53c3f24fa2"),
        english!("intonations", 2312, "031a105bf6bb2ebcd73a2c579ccfb42469b27266db0078af65ae298fd3588b21"),
        english!("en_dict", 168204, "1053f74a34af38abb6fbd64b7838dacbc655a687c48ce1bb663d364a127b05de"),
        english!("lang/gmw/en", 140, "4605d5330801de3641c6e366d15f129ea1f5ffbce8722642aba01ace07ab9c83"),
        english!("lang/gmw/en-US", 257, "41534c2a22df5dd4f1052ff9e1a33a3ea7bff5a26b5c02bdad5ba8ddb7524704")
    ] {
        "Bruno" => None,
        "Bella" => None,
        "Jasper" => None,
        "Luna" => None,
        "Rosie" => None,
        "Hugo" => None,
        "Kiki" => None,
        "Leo" => None
    }
    NANO_0_8_FP32: ("kitten-tts:nano-0.8-fp32", "onnxruntime", Synth::Kitten, &["en"], 2) [
        nano_0_8_fp32!("kitten_tts_nano_v0_8.onnx", 56767095, "320564d2615f235de972ca27a7f39551c94185cfa24ca85b07a29084135f1e5e"),
        nano_0_8_fp32!("config.json", 688, "b66006ccbeccd4de5fc3c9272059c47f5725df7215fd889785c03602652fab64"),
        nano_0_8_fp32!("voices.npz", 3278902, "8aa7cee235abb0739cb51e6559685f65a4dacd95568833d05699b1633f519b3f"),
        english!("phondata", 554740, "a0b643b155cb6b12628d9e7865b57d9fca0d35844614f2594a5e009c80c80bb4"),
        english!("phonindex", 43316, "384e5fa6f714ba5356c58008249b78699c31c1ad044b243068d263fb806b7d73"),
        english!("phontab", 58652, "1b40690667e1e9aa1ba5e5234773c799e7e72ea751426e5150423d53c3f24fa2"),
        english!("intonations", 2312, "031a105bf6bb2ebcd73a2c579ccfb42469b27266db0078af65ae298fd3588b21"),
        english!("en_dict", 168204, "1053f74a34af38abb6fbd64b7838dacbc655a687c48ce1bb663d364a127b05de"),
        english!("lang/gmw/en", 140, "4605d5330801de3641c6e366d15f129ea1f5ffbce8722642aba01ace07ab9c83"),
        english!("lang/gmw/en-US", 257, "41534c2a22df5dd4f1052ff9e1a33a3ea7bff5a26b5c02bdad5ba8ddb7524704")
    ] {
        "Bruno" => None,
        "Bella" => None,
        "Jasper" => None,
        "Luna" => None,
        "Rosie" => None,
        "Hugo" => None,
        "Kiki" => None,
        "Leo" => None
    }
    NANO_0_8_INT8: ("kitten-tts:nano-0.8-int8", "onnxruntime", Synth::Kitten, &["en"], 2) [
        nano_0_8_int8!("kitten_tts_nano_v0_8.onnx", 24369971, "f7b0afcbee92870b32b8e0276d855b954dc25470c9f051b376ac7eee537c76fc"),
        nano_0_8_int8!("config.json", 688, "b66006ccbeccd4de5fc3c9272059c47f5725df7215fd889785c03602652fab64"),
        nano_0_8_int8!("voices.npz", 3278902, "8aa7cee235abb0739cb51e6559685f65a4dacd95568833d05699b1633f519b3f"),
        english!("phondata", 554740, "a0b643b155cb6b12628d9e7865b57d9fca0d35844614f2594a5e009c80c80bb4"),
        english!("phonindex", 43316, "384e5fa6f714ba5356c58008249b78699c31c1ad044b243068d263fb806b7d73"),
        english!("phontab", 58652, "1b40690667e1e9aa1ba5e5234773c799e7e72ea751426e5150423d53c3f24fa2"),
        english!("intonations", 2312, "031a105bf6bb2ebcd73a2c579ccfb42469b27266db0078af65ae298fd3588b21"),
        english!("en_dict", 168204, "1053f74a34af38abb6fbd64b7838dacbc655a687c48ce1bb663d364a127b05de"),
        english!("lang/gmw/en", 140, "4605d5330801de3641c6e366d15f129ea1f5ffbce8722642aba01ace07ab9c83"),
        english!("lang/gmw/en-US", 257, "41534c2a22df5dd4f1052ff9e1a33a3ea7bff5a26b5c02bdad5ba8ddb7524704")
    ] {
        "Bruno" => None,
        "Bella" => None,
        "Jasper" => None,
        "Luna" => None,
        "Rosie" => None,
        "Hugo" => None,
        "Kiki" => None,
        "Leo" => None
    }
    MINI_0_1: ("kitten-tts:mini-0.1", "onnxruntime", Synth::Kitten, &["en"], 2) [
        mini_0_1!("kitten_tts_mini_v0_1.onnx", 166060559, "8e88125cbcb8194243be001b56ff1069188c2db3dc0197181ab2edf06393d68b"),
        mini_0_1!("config.json", 176, "047e80e9ed2b82d41397ff4ed7dfb0f87aa3b62c37e8165678939df7d62c0463"),
        mini_0_1!("voices.npz", 10294, "77258f1fa40dc0801ce69acda1e9d7461c4bcec5af28e73c1880f0fb4e91882e"),
        english!("phondata", 554740, "a0b643b155cb6b12628d9e7865b57d9fca0d35844614f2594a5e009c80c80bb4"),
        english!("phonindex", 43316, "384e5fa6f714ba5356c58008249b78699c31c1ad044b243068d263fb806b7d73"),
        english!("phontab", 58652, "1b40690667e1e9aa1ba5e5234773c799e7e72ea751426e5150423d53c3f24fa2"),
        english!("intonations", 2312, "031a105bf6bb2ebcd73a2c579ccfb42469b27266db0078af65ae298fd3588b21"),
        english!("en_dict", 168204, "1053f74a34af38abb6fbd64b7838dacbc655a687c48ce1bb663d364a127b05de"),
        english!("lang/gmw/en", 140, "4605d5330801de3641c6e366d15f129ea1f5ffbce8722642aba01ace07ab9c83"),
        english!("lang/gmw/en-US", 257, "41534c2a22df5dd4f1052ff9e1a33a3ea7bff5a26b5c02bdad5ba8ddb7524704")
    ] {
        "expr-voice-3-m" => None,
        "expr-voice-2-f" => None,
        "expr-voice-2-m" => None,
        "expr-voice-3-f" => None,
        "expr-voice-4-f" => None,
        "expr-voice-4-m" => None,
        "expr-voice-5-f" => None,
        "expr-voice-5-m" => None
    }
    NANO_0_1: ("kitten-tts:nano-0.1", "onnxruntime", Synth::Kitten, &["en"], 2) [
        nano_0_1!("kitten_tts_nano_v0_1.onnx", 23847845, "8818e8f06eb34bc9d17ba3987a9b513c5759e2f5f119b1242cfbb503d12bdc0a"),
        nano_0_1!("config.json", 177, "987312b7ca0b25dca88229a2002c891220d6cd5dcb8350107820c65dc4a62bb4"),
        nano_0_1!("voices.npz", 10294, "d1f3b3ce46c5fa79fa0019824bf572fea74f6a84c88b079cfecd700118d00b62"),
        english!("phondata", 554740, "a0b643b155cb6b12628d9e7865b57d9fca0d35844614f2594a5e009c80c80bb4"),
        english!("phonindex", 43316, "384e5fa6f714ba5356c58008249b78699c31c1ad044b243068d263fb806b7d73"),
        english!("phontab", 58652, "1b40690667e1e9aa1ba5e5234773c799e7e72ea751426e5150423d53c3f24fa2"),
        english!("intonations", 2312, "031a105bf6bb2ebcd73a2c579ccfb42469b27266db0078af65ae298fd3588b21"),
        english!("en_dict", 168204, "1053f74a34af38abb6fbd64b7838dacbc655a687c48ce1bb663d364a127b05de"),
        english!("lang/gmw/en", 140, "4605d5330801de3641c6e366d15f129ea1f5ffbce8722642aba01ace07ab9c83"),
        english!("lang/gmw/en-US", 257, "41534c2a22df5dd4f1052ff9e1a33a3ea7bff5a26b5c02bdad5ba8ddb7524704")
    ] {
        "expr-voice-3-m" => None,
        "expr-voice-2-f" => None,
        "expr-voice-2-m" => None,
        "expr-voice-3-f" => None,
        "expr-voice-4-f" => None,
        "expr-voice-4-m" => None,
        "expr-voice-5-f" => None,
        "expr-voice-5-m" => None
    }
    NANO_0_2: ("kitten-tts:nano-0.2", "onnxruntime", Synth::Kitten, &["en"], 2) [
        nano_0_2!("kitten_tts_nano_v0_2.onnx", 23804156, "42fa8809db319cd7c4c83b3c501e2313bf90edf610235291cad605e4adcb242d"),
        nano_0_2!("config.json", 177, "010e4433f375686c65b6bff1469ab51e9ee0f77a3f4af1aa89079200126b21ba"),
        nano_0_2!("voices.npz", 10294, "77258f1fa40dc0801ce69acda1e9d7461c4bcec5af28e73c1880f0fb4e91882e"),
        english!("phondata", 554740, "a0b643b155cb6b12628d9e7865b57d9fca0d35844614f2594a5e009c80c80bb4"),
        english!("phonindex", 43316, "384e5fa6f714ba5356c58008249b78699c31c1ad044b243068d263fb806b7d73"),
        english!("phontab", 58652, "1b40690667e1e9aa1ba5e5234773c799e7e72ea751426e5150423d53c3f24fa2"),
        english!("intonations", 2312, "031a105bf6bb2ebcd73a2c579ccfb42469b27266db0078af65ae298fd3588b21"),
        english!("en_dict", 168204, "1053f74a34af38abb6fbd64b7838dacbc655a687c48ce1bb663d364a127b05de"),
        english!("lang/gmw/en", 140, "4605d5330801de3641c6e366d15f129ea1f5ffbce8722642aba01ace07ab9c83"),
        english!("lang/gmw/en-US", 257, "41534c2a22df5dd4f1052ff9e1a33a3ea7bff5a26b5c02bdad5ba8ddb7524704")
    ] {
        "expr-voice-3-m" => None,
        "expr-voice-2-f" => None,
        "expr-voice-2-m" => None,
        "expr-voice-3-f" => None,
        "expr-voice-4-f" => None,
        "expr-voice-4-m" => None,
        "expr-voice-5-f" => None,
        "expr-voice-5-m" => None
    }
    CHAT: ("chattts:en", "onnxruntime", Synth::Chat, &["en"], 3) [
        livebabel_chattts_onnx!("chattts-int8/gpt_prefill.int8.onnx", 256337910, "8c9a749a8ad95d41b8cc673f2c233ca8a364257ce19c287376ec17a7be19a422"),
        livebabel_chattts_onnx!("chattts-int8/gpt_decode.int8.onnx", 195347993, "e709fc383edc234def45fe13699a568d829a5e1895487c5e2222be378bd873f4"),
        livebabel_chattts_onnx!("chattts-int8/decoder.int8.onnx", 26388551, "15c0afe0a0d3e3ecfb842c63add3ac1c9e914be96ea4795cf9199c909448309d"),
        livebabel_chattts_onnx!("chattts-int8/vocos.int8.onnx", 13734664, "2980a8b99f7cd0848c75e9d80818af3eee213d702ba7eb588a11739170aa60d0"),
        chattts!("asset/tokenizer/tokenizer.json", 448604, "843838a64e121e23e774cc75874c6fe862198d9f7dd43747914633a8fd89c20e")
    ] {
        "314" => None
    }
    QWEN_SMALL: ("qwen3-tts:0.6b-customvoice", "candle", Synth::Qwen, &["en","ja","zh","ko","es","fr","de","pt","it","ru"], 9) [
        qwen3_tts_12hz_0_6b_customvoice!("config.json", 4908, "81aca2b6fac304944d8acf345272d8a9a727d5fc2e2e66b222ab4729340c7455"),
        qwen3_tts_12hz_0_6b_customvoice!("model.safetensors", 1811626576, "bc3c7e785eb961179c25450d1acff03f839e0002f2f3a5aeb67b5735c0fa2adb"),
        qwen3_tts_12hz_0_6b_customvoice!("speech_tokenizer/model.safetensors", 682293092, "836b7b357f5ea43e889936a3709af68dfe3751881acefe4ecf0dbd30ba571258"),
        qwen3_tts_12hz_0_6b_customvoice!("vocab.json", 2776833, "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910"),
        qwen3_tts_12hz_0_6b_customvoice!("merges.txt", 1671839, "599bab54075088774b1733fde865d5bd747cbcc7a547c5bc12610e874e26f5e3"),
        qwen3_tts_12hz_0_6b_customvoice!("tokenizer_config.json", 7344, "dc3c31c3bdaedd5016382bb3cbe07323026775ad51f5a4fb564505992ae4a670")
    ] {
        "Aiden" => None,
        "Ryan" => None,
        "Ono_Anna" => None,
        "Sohee" => None,
        "Vivian" => None,
        "Serena" => None,
        "Uncle_Fu" => None,
        "Dylan" => None,
        "Eric" => None
    }
    QWEN_LARGE: ("qwen3-tts:1.7b-customvoice", "candle", Synth::Qwen, &["en","ja","zh","ko","es","fr","de","pt","it","ru"], 16) [
        qwen3_tts_12hz_1_7b_customvoice!("config.json", 4908, "17a07f527a1c25ea30b4e023a184482a23d3e279d697b1dc81b1bde498d29cf9"),
        qwen3_tts_12hz_1_7b_customvoice!("model.safetensors", 3833402552, "38b1d5971bdbd982b561cccec982669a53b0537c3cf5e9bd4778ed07bb2f5137"),
        qwen3_tts_12hz_1_7b_customvoice!("speech_tokenizer/model.safetensors", 682293092, "836b7b357f5ea43e889936a3709af68dfe3751881acefe4ecf0dbd30ba571258"),
        qwen3_tts_12hz_1_7b_customvoice!("vocab.json", 2776833, "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910"),
        qwen3_tts_12hz_1_7b_customvoice!("merges.txt", 1671839, "599bab54075088774b1733fde865d5bd747cbcc7a547c5bc12610e874e26f5e3"),
        qwen3_tts_12hz_1_7b_customvoice!("tokenizer_config.json", 7344, "dc3c31c3bdaedd5016382bb3cbe07323026775ad51f5a4fb564505992ae4a670")
    ] {
        "Aiden" => None,
        "Ryan" => None,
        "Ono_Anna" => None,
        "Sohee" => None,
        "Vivian" => None,
        "Serena" => None,
        "Uncle_Fu" => None,
        "Dylan" => None,
        "Eric" => None
    }
    OMNI: ("omnivoice:0.6b", "candle", Synth::Omni, &["en"], 10) [
        omnivoice!("config.json", 2238, "5e359117e13b420c5e0c925d4aba650d624767131f1d1746928f8b850d5dc372"),
        omnivoice!("model.safetensors", 2450344112, "730839316de585f4c8298ec0e1712efc10fb19c6fa4e36eb741cb8d51ebcf6aa"),
        omnivoice!("tokenizer.json", 11423986, "408f669b7e2b045fdf54201d815bd364e6667dbd845115da81239c40bc6dcfd1"),
        omnivoice!("tokenizer_config.json", 533, "49f78845596a82bf15c83673794bdf9f76f812b11f60ab6a2239d9be65b00676"),
        omnivoice!("audio_tokenizer/config.json", 2531, "eefb20806f7104e77c9a5277c9df0f9bb8826b08eb1d4e8ab2b9829b6ef9fac1"),
        omnivoice!("audio_tokenizer/model.safetensors", 805665628, "fe7c5e8785e0a05833e1bfc3e002ec7f55af21e306b2e7154a448c1f54ccfb0d"),
        omnivoice!("audio_tokenizer/preprocessor_config.json", 206, "ae61eea88558608ee2fa86d2aec9fce8d99a5ff75d09cb7651ccce21ae1d9084")
    ] {
        "stock" => None
    }
}

pub(super) const QWEN_BASE_SMALL: &[Asset] = &[
    qwen3_tts_12hz_0_6b_base!(
        "config.json",
        4494,
        "2e714c787c8edb98b05432685cddb634add2de4d4e645f653d68251ef72ba011"
    ),
    qwen3_tts_12hz_0_6b_base!(
        "model.safetensors",
        1829344272,
        "180b3b10eb1c9f1b4db7806d5475bae3071c0243c299d49926bab1da3b6946f6"
    ),
    qwen3_tts_12hz_0_6b_base!(
        "speech_tokenizer/model.safetensors",
        682293092,
        "836b7b357f5ea43e889936a3709af68dfe3751881acefe4ecf0dbd30ba571258"
    ),
    qwen3_tts_12hz_0_6b_base!(
        "vocab.json",
        2776833,
        "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910"
    ),
    qwen3_tts_12hz_0_6b_base!(
        "merges.txt",
        1671839,
        "599bab54075088774b1733fde865d5bd747cbcc7a547c5bc12610e874e26f5e3"
    ),
    qwen3_tts_12hz_0_6b_base!(
        "tokenizer_config.json",
        7344,
        "dc3c31c3bdaedd5016382bb3cbe07323026775ad51f5a4fb564505992ae4a670"
    ),
];

pub(super) const QWEN_BASE_LARGE: &[Asset] = &[
    qwen3_tts_12hz_1_7b_base!(
        "config.json",
        4494,
        "b4f01752d15a488abde3e1ab44723ae4f4b9e68a4037257b098b3737893cc1f9"
    ),
    qwen3_tts_12hz_1_7b_base!(
        "model.safetensors",
        3857413744,
        "38fc7fc51c5e776e840414b6fd443962e9411b9654888fd7913e4da643cb857c"
    ),
    qwen3_tts_12hz_1_7b_base!(
        "speech_tokenizer/model.safetensors",
        682293092,
        "836b7b357f5ea43e889936a3709af68dfe3751881acefe4ecf0dbd30ba571258"
    ),
    qwen3_tts_12hz_1_7b_base!(
        "vocab.json",
        2776833,
        "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910"
    ),
    qwen3_tts_12hz_1_7b_base!(
        "merges.txt",
        1671839,
        "599bab54075088774b1733fde865d5bd747cbcc7a547c5bc12610e874e26f5e3"
    ),
    qwen3_tts_12hz_1_7b_base!(
        "tokenizer_config.json",
        7344,
        "dc3c31c3bdaedd5016382bb3cbe07323026775ad51f5a4fb564505992ae4a670"
    ),
];

pub(super) const VOXCPM: &[Asset] = &[
    voxcpm2!(
        "config.json",
        4336,
        "405f0dcd92f7feba6011ed4eac5c8d4f74cba9712f07fd5cfa3063bbdd95402c"
    ),
    voxcpm2!(
        "model.safetensors",
        4580080592,
        "f7f964cfa9da23653baec6e6f7750719977ad944ed9f95fe52fe3a620506891d"
    ),
    voxcpm2!(
        "tokenizer.json",
        3676772,
        "f8984687e4a92a3503d521396d454b7d68e9fdaab2a0288eb3536c7c1aa4bc20"
    ),
    voxcpm2!(
        "audiovae.pth",
        376951122,
        "94b5d51e107e0507d4acc976cfdadb64edd6fd06d1f751dadbf2fd1594274bf1"
    ),
];
