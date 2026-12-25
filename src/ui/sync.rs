use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::api::models::{
    jellyfin_ids_equal, normalize_jellyfin_id, LibraryChangeDelta, UserDataChangeItem, UserDataDto,
};

pub const CONTENT_CHANGE_DEBOUNCE: Duration = Duration::from_millis(600);
pub const LOCAL_ECHO_TTL: Duration = Duration::from_secs(3);

#[derive(Debug, Default, Clone, PartialEq)]
pub struct PendingSync {
    pub full_refresh: bool,
    pub user_data: Vec<UserDataChangeItem>,
    pub library: LibraryChangeDelta,
}

impl PendingSync {
    pub fn is_empty(&self) -> bool {
        !self.full_refresh && self.user_data.is_empty() && self.library.is_empty()
    }
}

/// Coalesces WebSocket/playback sync bursts, filters local watch echoes, and
/// defers background UI refreshes while `mpv` is playing.
#[derive(Debug, Default)]
pub struct SyncCoalescer {
    pending: PendingSync,
    local_echoes: HashMap<String, (Instant, UserDataDto)>,
}

impl SyncCoalescer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_local_user_data(&mut self, now: Instant, item_id: &str, user_data: &UserDataDto) {
        self.local_echoes.retain(|_, (until, _)| *until > now);
        let key = normalize_jellyfin_id(item_id);
        if !key.is_empty() {
            self.local_echoes
                .insert(key, (now + LOCAL_ECHO_TTL, user_data.clone()));
        }
    }

    pub fn push_user_data(
        &mut self,
        now: Instant,
        items: Vec<UserDataChangeItem>,
        playing: bool,
    ) -> bool {
        self.local_echoes.retain(|_, (until, _)| *until > now);
        let mut added = false;
        for item in items {
            if item.item_id.is_empty() || self.is_local_echo(&item) {
                continue;
            }
            upsert(&mut self.pending.user_data, item);
            added = true;
        }
        added && !playing
    }

    pub fn push_library_changed(&mut self, delta: LibraryChangeDelta, playing: bool) -> bool {
        if delta.is_empty() {
            return self.push_content_changed(playing);
        }
        self.pending.library.merge(delta);
        !playing
    }

    pub fn push_content_changed(&mut self, playing: bool) -> bool {
        self.pending.full_refresh = true;
        !playing
    }

    pub fn take_pending(&mut self) -> Option<PendingSync> {
        (!self.pending.is_empty()).then(|| std::mem::take(&mut self.pending))
    }

    pub fn requeue_while_playing(&mut self, incoming: PendingSync) {
        self.pending.full_refresh |= incoming.full_refresh;
        for item in incoming.user_data {
            upsert(&mut self.pending.user_data, item);
        }
        self.pending.library.merge(incoming.library);
    }

    pub fn clear(&mut self) {
        self.pending = PendingSync::default();
        self.local_echoes.clear();
    }

    fn is_local_echo(&self, item: &UserDataChangeItem) -> bool {
        self.local_echoes
            .get(&normalize_jellyfin_id(&item.item_id))
            .is_some_and(|(_, rec)| {
                rec.played == item.user_data.played
                    && rec.playback_position_ticks.unwrap_or(0)
                        == item.user_data.playback_position_ticks.unwrap_or(0)
            })
    }
}

fn upsert(target: &mut Vec<UserDataChangeItem>, incoming: UserDataChangeItem) {
    if let Some(slot) = target
        .iter_mut()
        .find(|i| jellyfin_ids_equal(&i.item_id, &incoming.item_id))
    {
        *slot = incoming;
    } else {
        target.push(incoming);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, played: bool, ticks: Option<i64>) -> UserDataChangeItem {
        UserDataChangeItem {
            item_id: id.into(),
            user_data: UserDataDto {
                played: Some(played),
                playback_position_ticks: ticks,
                ..Default::default()
            },
        }
    }

    #[test]
    fn coalesces_bursts_filters_echoes_and_defers_during_playback() {
        let mut c = SyncCoalescer::new();
        let now = Instant::now();
        for i in 0..10 {
            let d = LibraryChangeDelta {
                item_ids: vec![format!("m-{i}")],
                folder_ids: vec!["lib-movies".into()],
                ..Default::default()
            };
            assert!(c.push_library_changed(d, false));
        }
        assert!(c.push_user_data(
            now,
            vec![item("ep-1", false, Some(50)), item("EP-1", true, Some(0))],
            false
        ));
        let batch = c.take_pending().unwrap();
        assert!(
            !batch.full_refresh
                && batch.library.item_ids.len() == 10
                && batch.library.folder_ids == vec!["lib-movies"]
        );
        assert_eq!(
            (batch.user_data.len(), batch.user_data[0].user_data.played),
            (1, Some(true))
        );

        // Local watch-toggle echo (hyphenated uppercase GUID) is suppressed.
        c.record_local_user_data(
            now,
            "1234567890abcdef1234567890abcdef",
            &item("", true, Some(0)).user_data,
        );
        assert!(!c.push_user_data(
            now + Duration::from_millis(100),
            vec![item("12345678-90AB-CDEF-1234-567890ABCDEF", true, None)],
            false
        ));
        assert!(c.take_pending().is_none());

        // Active playback suppresses background flushes until playback stops.
        for ticks in [100_000_000, 300_000_000] {
            assert!(!c.push_user_data(now, vec![item("ep-live", false, Some(ticks))], true));
        }
        assert!(c.push_content_changed(false));
        let flushed = c.take_pending().unwrap();
        assert!(
            flushed.full_refresh
                && flushed.user_data[0].user_data.playback_position_ticks == Some(300_000_000)
        );
        c.requeue_while_playing(flushed);
        assert!(c.take_pending().unwrap().full_refresh);
    }
}
