//! One system transport session per playing media generation and top-level HWND.
use super::{Action, Commands, Snapshot};
use std::{marker::PhantomData, rc::Rc};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Media::{
        MediaPlaybackStatus as Status, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
        SystemMediaTransportControls as Controls, SystemMediaTransportControlsButton as Button,
        SystemMediaTransportControlsButtonPressedEventArgs as Pressed,
        SystemMediaTransportControlsTimelineProperties as Timeline,
    },
    Win32::{
        Foundation::HWND,
        System::WinRT::{
            ISystemMediaTransportControlsInterop, RO_INIT_SINGLETHREADED, RoInitialize,
            RoUninitialize,
        },
    },
    core::{HSTRING, Result, factory},
};

struct Apartment(PhantomData<Rc<()>>);

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: constructed once per successful RoInitialize, never moved off this thread.
        unsafe { RoUninitialize() }
    }
}

pub(super) struct Session {
    controls: Controls,
    buttons: Option<i64>,
    seek: Option<i64>,
    // Must outlive the WinRT objects above.
    _apartment: Apartment,
}

fn time(us: i64) -> TimeSpan {
    TimeSpan {
        Duration: us.max(0).saturating_mul(10),
    }
}

impl Session {
    pub(super) fn new(hwnd: isize, state: &Snapshot, send: Commands) -> Option<Self> {
        if hwnd == 0 {
            return None;
        }
        Self::open(hwnd, state, send)
            .inspect_err(|error| {
                tracing::warn!(%error, "SMTC unavailable");
            })
            .ok()
    }

    fn open(hwnd: isize, state: &Snapshot, send: Commands) -> Result<Self> {
        // SAFETY: match winit's OLE apartment on the UI thread.
        unsafe { RoInitialize(RO_INIT_SINGLETHREADED)? };
        let apartment = Apartment(PhantomData);
        // SAFETY: the caller passes the live, local top-level winit window.
        let controls = unsafe {
            factory::<Controls, ISystemMediaTransportControlsInterop>()?
                .GetForWindow::<Controls>(HWND(hwnd as *mut _))?
        };
        let mut session = Self {
            controls,
            buttons: None,
            seek: None,
            _apartment: apartment,
        };
        let c = &session.controls;
        let generation = state.generation;
        let buttons = send.clone();
        session.buttons = Some(
            c.ButtonPressed(&TypedEventHandler::<Controls, Pressed>::new(
                move |_, args| {
                    let action = match args.ok()?.Button()? {
                        Button::Play => Action::Play,
                        Button::Pause => Action::Pause,
                        Button::Next => Action::Next,
                        Button::Previous => Action::Previous,
                        _ => return Ok(()),
                    };
                    let _ = buttons.try_send((generation, action));
                    Ok(())
                },
            ))?,
        );
        session.seek =
            Some(c.PlaybackPositionChangeRequested(&TypedEventHandler::<
                Controls,
                PlaybackPositionChangeRequestedEventArgs,
            >::new(move |_, args| {
                let us = args.ok()?.RequestedPlaybackPosition()?.Duration.max(0) / 10;
                let _ = send.try_send((generation, Action::Seek(us)));
                Ok(())
            }))?);
        c.SetIsPlayEnabled(true)?;
        c.SetIsPauseEnabled(true)?;
        c.SetIsNextEnabled(true)?;
        c.SetIsPreviousEnabled(true)?;
        let display = c.DisplayUpdater()?;
        display.ClearAll()?;
        let title = HSTRING::from(state.title.as_str());
        if state.video {
            display.SetType(MediaPlaybackType::Video)?;
            display.VideoProperties()?.SetTitle(&title)?;
        } else {
            display.SetType(MediaPlaybackType::Music)?;
            display.MusicProperties()?.SetTitle(&title)?;
        }
        display.Update()?;
        c.SetIsEnabled(true)?;
        session.publish(state)?;
        tracing::info!("SMTC active");
        Ok(session)
    }

    pub(super) fn update(&mut self, state: &Snapshot) {
        if let Err(error) = self.publish(state) {
            tracing::debug!(%error, "SMTC update failed");
        }
    }

    fn publish(&self, state: &Snapshot) -> Result<()> {
        self.controls.SetPlaybackStatus(if state.playing {
            Status::Playing
        } else {
            Status::Paused
        })?;
        let timeline = Timeline::new()?;
        let end = time(state.duration_us);
        timeline.SetStartTime(time(0))?;
        timeline.SetEndTime(end)?;
        timeline.SetMinSeekTime(time(0))?;
        timeline.SetMaxSeekTime(end)?;
        timeline.SetPosition(time(state.position_us.min(state.duration_us)))?;
        self.controls.UpdateTimelineProperties(&timeline)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let c = &self.controls;
        if let Some(token) = self.buttons.take() {
            let _ = c.RemoveButtonPressed(token);
        }
        if let Some(token) = self.seek.take() {
            let _ = c.RemovePlaybackPositionChangeRequested(token);
        }
        let _ = c.SetPlaybackStatus(Status::Closed);
        let _ = c.SetIsEnabled(false);
    }
}
