//! One worker serializes bus lifetimes. D-Bus never holds a UI lock.
use super::{Action, Commands, Snapshot};
use crossbeam_channel::{Receiver, Sender};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use zbus::{
    blocking::connection::Builder,
    fdo,
    zvariant::{ObjectPath, OwnedValue, Str},
};

const PATH: &str = "/org/mpris/MediaPlayer2";

type Job = (Snapshot, Commands, Receiver<Snapshot>);
thread_local! {
    static SUBMIT: Box<dyn Fn(Job)> = Box::new(crate::latest::latest_worker("mpris", |job| {
        if let Err(error) = serve(job) {
            tracing::debug!(%error, "MPRIS unavailable");
        }
    }));
}

// Disconnect the worker on drop. Replacing pending snapshots never waits for the bus.
pub(super) struct Session(Sender<Snapshot>, Receiver<Snapshot>);
impl Session {
    pub(super) fn new(_: isize, state: &Snapshot, send: Commands) -> Option<Self> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        SUBMIT.with(|submit| submit((state.clone(), send, rx.clone())));
        Some(Self(tx, rx))
    }
    pub(super) fn update(&mut self, state: &Snapshot) {
        let _ = self.1.try_recv();
        let _ = self.0.try_send(state.clone());
    }
}

struct Root;
#[zbus::interface(name = "org.mpris.MediaPlayer2", spawn = false)]
impl Root {
    #[zbus(property)]
    fn identity(&self) -> &str {
        "Koma"
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> &str {
        "org.koma.Koma"
    }
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

#[derive(Clone)]
struct Player {
    state: Arc<Mutex<Snapshot>>,
    send: Commands,
    track: ObjectPath<'static>,
}
impl Player {
    fn snapshot(&self) -> std::sync::MutexGuard<'_, Snapshot> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn request(&self, action: Action) -> fdo::Result<()> {
        self.send
            .try_send((self.snapshot().generation, action))
            .map_err(|_| fdo::Error::Failed("Player unavailable".into()))
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player", spawn = false)]
impl Player {
    fn play(&self) -> fdo::Result<()> {
        self.request(Action::Play)
    }
    fn pause(&self) -> fdo::Result<()> {
        self.request(Action::Pause)
    }
    fn play_pause(&self) -> fdo::Result<()> {
        self.request(Action::Toggle)
    }
    fn next(&self) -> fdo::Result<()> {
        if self.can_go_next() {
            self.request(Action::Next)
        } else {
            Ok(())
        }
    }
    fn previous(&self) -> fdo::Result<()> {
        if self.can_go_previous() {
            self.request(Action::Previous)
        } else {
            Ok(())
        }
    }
    fn seek(&self, offset: i64) -> fdo::Result<()> {
        let target = self.position().saturating_add(offset).max(0);
        if !self.can_seek() {
            return Ok(());
        }
        if target >= self.snapshot().duration_us {
            return self.next();
        }
        self.request(Action::Seek(target))
    }
    fn set_position(&self, track_id: ObjectPath<'_>, position: i64) -> fdo::Result<()> {
        if track_id == self.track && (0..self.snapshot().duration_us).contains(&position) {
            self.request(Action::Seek(position))?;
        }
        Ok(())
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.snapshot().duration_us > 0
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.snapshot().can_navigate
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.can_go_next()
    }
    #[zbus(property)]
    fn playback_status(&self) -> &str {
        if self.snapshot().playing {
            "Playing"
        } else {
            "Paused"
        }
    }
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        self.snapshot().position_us
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        self.snapshot().rate
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let s = self.snapshot();
        let mut map = HashMap::from([
            ("mpris:trackid".into(), self.track.clone().into()),
            ("xesam:title".into(), Str::from(s.title.as_str()).into()),
        ]);
        if s.duration_us > 0 {
            map.insert("mpris:length".into(), s.duration_us.into());
        }
        map
    }
}

fn serve((initial, send, updates): Job) -> anyhow::Result<()> {
    let id = initial.generation;
    let service = format!(
        "org.mpris.MediaPlayer2.Koma.instance{}.g{id}",
        std::process::id()
    );
    let player = Player {
        state: Arc::new(Mutex::new(initial)),
        send,
        track: ObjectPath::try_from(format!("{PATH}/track/{id}"))?,
    };
    let conn = Builder::session()?
        .method_timeout(std::time::Duration::from_secs(3))
        .serve_at(PATH, Root)?
        .serve_at(PATH, player.clone())?
        .name(service.as_str())?
        .build()?;
    tracing::info!(%service,"MPRIS active");
    for update in updates {
        let changed = {
            let mut s = player.snapshot();
            let changed = s.playing != update.playing
                || s.rate != update.rate
                || s.title != update.title
                || s.duration_us != update.duration_us
                || s.can_navigate != update.can_navigate;
            *s = update;
            changed
        };
        if changed {
            let properties: HashMap<&str, OwnedValue> = HashMap::from([
                ("PlaybackStatus", Str::from(player.playback_status()).into()),
                ("Metadata", player.metadata().into()),
                ("Rate", player.rate().into()),
                ("CanGoNext", player.can_go_next().into()),
                ("CanGoPrevious", player.can_go_previous().into()),
                ("CanSeek", player.can_seek().into()),
            ]);
            conn.emit_signal(
                None::<&str>,
                PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(
                    "org.mpris.MediaPlayer2.Player",
                    properties,
                    Vec::<String>::new(),
                ),
            )?;
        }
    }
    conn.close()?;
    Ok(())
}
