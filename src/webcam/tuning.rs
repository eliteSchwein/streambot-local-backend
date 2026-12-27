//! The filters of a microphone. Every value of `values` can be changed in a running ffmpeg; the filters are there
//! with neutral values when they are not used, so tuning by ear does not interrupt a stream.
use super::microphones::{Microphone, GATE_OFF};
use std::collections::HashMap;

/// The gate's own threshold (0.017783) in dB. ffmpeg confirms a new threshold but keeps the old one, so the level the
/// gate listens to is changed instead; the sound itself is not.
const GATE_THRESHOLD: f64 = -35.0;

/// One option of a filter.
#[derive(Debug, Clone, PartialEq)]
pub struct Setting { filter: &'static str, option: &'static str, value: String }

/// What ffmpeg does not change while it runs.
fn fixed_options(filter: &str) -> &'static str {
    match filter {
        // Everything quieter than this per frequency band counts as noise.
        "afftdn" => ":nf=-35",
        "bass" => ":f=120",
        "treble" => ":f=6000",
        "sidechaingate" => ":threshold=0.017783:ratio=10:attack=5:release=200",
        "acompressor" => ":attack=5:release=120",
        _ => "",
    }
}

fn factor(decibels: f64) -> f64 { 10f64.powf(decibels / 20.0) }

/// In the order of the filters.
pub fn settings(microphone: &Microphone) -> Vec<Setting> {
    let mut settings = Vec::new();
    let mut set = |filter, option, value: String| settings.push(Setting { filter, option, value });
    let number = |value: f64| format!("{value:.6}").trim_end_matches('0').trim_end_matches('.').to_owned();
    set("highpass", "f", microphone.low_cut.max(10).to_string());
    if microphone.noise_reduction { set("afftdn", "nr", microphone.noise_strength.to_string()); }
    set("bass", "g", microphone.bass.to_string());
    set("treble", "g", microphone.treble.to_string());
    // `range` is what is left while the gate is closed.
    set("sidechaingate", "level_sc", number(factor(GATE_THRESHOLD - microphone.gate as f64)));
    set("sidechaingate", "range", if microphone.gate <= GATE_OFF { "1" } else { "0.01" }.into());
    let amount = microphone.compressor as f64 / 100.0;
    let (threshold, ratio) = (-10.0 - 20.0 * amount, 1.0 + 5.0 * amount);
    set("acompressor", "threshold", number(factor(threshold)));
    set("acompressor", "ratio", number(ratio));
    // Gives back half of what it takes from a signal at full scale.
    set("acompressor", "makeup", number(factor(-threshold * (1.0 - 1.0 / ratio) / 2.0)));
    set("volume", "volume", number(microphone.gain()));
    // One value per channel: with `all` a change would only be certain for the first one.
    set("adelay", "delays", format!("{0}|{0}", microphone.delay));
    settings
}

/// The filters of the microphone at `index` as a chain. The current values are in it from the start: a muted
/// microphone is never audible.
pub fn chain(index: usize, settings: &[Setting]) -> String {
    settings.chunk_by(|a, b| a.filter == b.filter).map(|options| {
        let filter = options[0].filter;
        let values: Vec<String> = options.iter().map(|setting| format!("{}={}", setting.option, setting.value)).collect();
        // The gate listens to a second input: here the microphone itself.
        let inputs = if filter == "sidechaingate" { format!("asplit[sound{index}][gate{index}];[sound{index}][gate{index}]") } else { String::new() };
        format!("{inputs}{filter}@mic{index}={}{}", values.join(":"), fixed_options(filter))
    }).collect::<Vec<_>>().join(",")
}

/// What a running ffmpeg was told, per microphone in the order of its inputs.
pub struct Told(Vec<(String, Vec<Setting>)>);

impl Told {
    pub fn new<'a>(microphones: impl IntoIterator<Item = &'a Microphone>) -> Self { Self(microphones.into_iter().map(|microphone| (microphone.id.clone(), settings(microphone))).collect()) }

    pub fn chains(&self) -> impl Iterator<Item = String> + '_ { self.0.iter().enumerate().map(|(index, (_, settings))| chain(index, settings)) }

    /// The ffmpeg commands for everything that changed. A microphone that is gone is silent.
    pub fn changes(&mut self, microphones: &[Microphone]) -> Vec<String> {
        let (mut volumes, mut commands) = (Vec::new(), Vec::new());
        for (index, (id, told)) in self.0.iter_mut().enumerate() {
            let current = microphones.iter().find(|microphone| &microphone.id == id).map(settings);
            let wanted: Option<HashMap<_, _>> = current.map(|settings| settings.into_iter().map(|setting| ((setting.filter, setting.option), setting.value)).collect());
            for setting in told {
                let value = match &wanted {
                    // Switching the noise reduction restarts the stream, that is not a change of a value.
                    Some(wanted) => match wanted.get(&(setting.filter, setting.option)) { Some(value) => value.clone(), None => continue },
                    None if setting.filter == "volume" => "0".into(),
                    None => continue,
                };
                if setting.value == value { continue; }
                // ffmpeg takes one command after the other: a mute does not wait for the filters.
                if setting.filter == "volume" { &mut volumes } else { &mut commands }.push(format!("c{}@mic{index} -1 {} {value}\n", setting.filter, setting.option));
                setting.value = value;
            }
        }
        volumes.append(&mut commands);
        volumes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn microphone(id: &str) -> Microphone { Microphone { low_cut: 0, ..Microphone::new(id.into(), id.into(), id.into()) } }

    #[test]
    fn an_untuned_microphone_has_neutral_filters() {
        assert_eq!(chain(0, &settings(&microphone("a"))), "highpass@mic0=f=10,bass@mic0=g=0:f=120,treble@mic0=g=0:f=6000,\
            asplit[sound0][gate0];[sound0][gate0]sidechaingate@mic0=level_sc=17.782794:range=1:threshold=0.017783:ratio=10:attack=5:release=200,acompressor@mic0=threshold=0.316228:ratio=1:makeup=1:attack=5:release=120,\
            volume@mic0=volume=1,adelay@mic0=delays=0|0");
    }

    #[test]
    fn only_what_changed_is_sent() {
        let (a, b) = (microphone("a"), Microphone { muted: true, noise_reduction: true, ..microphone("b") });
        let mut told = Told::new([&a, &b]);
        assert!(told.changes(&[b.clone(), a.clone()]).is_empty(), "the order of the list does not matter");
        let tuned = [Microphone { muted: true, gate: -40, compressor: 100, ..a.clone() }, Microphone { muted: false, volume: 150, noise_strength: 24, bass: -3, delay: 120, ..b.clone() }];
        assert_eq!(told.changes(&tuned), ["cvolume@mic0 -1 volume 0\n", "cvolume@mic1 -1 volume 1.5\n", "csidechaingate@mic0 -1 level_sc 1.778279\n", "csidechaingate@mic0 -1 range 0.01\n", "cacompressor@mic0 -1 threshold 0.031623\n", "cacompressor@mic0 -1 ratio 6\n",
            "cacompressor@mic0 -1 makeup 4.216965\n", "cafftdn@mic1 -1 nr 24\n", "cbass@mic1 -1 g -3\n", "cadelay@mic1 -1 delays 120|120\n"]);
        assert!(told.changes(&tuned).is_empty());
        assert_eq!(told.changes(&tuned[..1]), ["cvolume@mic1 -1 volume 0\n"], "a removed microphone is silent");
    }
}
