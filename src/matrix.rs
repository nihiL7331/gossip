use std::time::Duration;

use matrix_sdk::{
    Client,
    config::SyncSettings,
    ruma::{
        OwnedEventId, OwnedRoomId, UInt,
        api::client::{filter::FilterDefinition, sync::sync_events::v3::Filter},
        events::{
            AnySyncMessageLikeEvent, AnySyncTimelineEvent, SyncMessageLikeEvent,
            room::message::Relation,
        },
        presence::PresenceState,
    },
};
use tokio::sync::mpsc;

pub struct Message {
    pub id: OwnedEventId,
    pub sender: String,
    pub body: String,
}

pub struct RoomUpdate {
    pub id: OwnedRoomId,
    pub name: String,
    pub reset: bool,
    pub messages: Vec<Message>,
    pub redacted: Vec<OwnedEventId>,
}

pub struct SyncUpdate {
    pub joined: Vec<RoomUpdate>,
    pub left: Vec<OwnedRoomId>,
}

pub async fn sync(client: Client, updates: mpsc::Sender<Result<SyncUpdate, String>>) {
    let mut filter = FilterDefinition::default();
    filter.room.timeline.limit = Some(UInt::new(25).expect("25 is a valid Matrix integer"));
    let settings = SyncSettings::default()
        .timeout(Duration::from_secs(30))
        .set_presence(PresenceState::Offline)
        .filter(Filter::FilterDefinition(filter));

    loop {
        let response = match client.sync_once(settings.clone()).await {
            Ok(response) => response,
            Err(error) => {
                if updates
                    .send(Err(clean(&error.to_string(), 250, false)))
                    .await
                    .is_err()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        let mut joined = Vec::new();
        for (id, changed) in response.rooms.joined {
            let Some(room) = client.get_room(&id).filter(|room| !room.is_space()) else {
                continue;
            };
            let name = match room.display_name().await {
                Ok(name) => name.to_string(),
                Err(_) => id.to_string(),
            };
            let mut messages = Vec::new();
            let mut redacted = Vec::new();
            for event in changed.timeline.events {
                let Ok(AnySyncTimelineEvent::MessageLike(event)) = event.raw().deserialize() else {
                    continue;
                };
                let (id, sender, body) = match event {
                    AnySyncMessageLikeEvent::RoomMessage(SyncMessageLikeEvent::Original(event)) => {
                        if matches!(event.content.relates_to, Some(Relation::Replacement(_))) {
                            continue;
                        }
                        (
                            event.event_id,
                            event.sender,
                            clean(event.content.body(), 4000, true),
                        )
                    }
                    AnySyncMessageLikeEvent::RoomEncrypted(event) => (
                        event.event_id().to_owned(),
                        event.sender().to_owned(),
                        "[Encrypted message]".into(),
                    ),
                    AnySyncMessageLikeEvent::RoomRedaction(event) => {
                        let rules = room.clone_info().room_version_rules_or_default();
                        if let Some(target) = event.redacts(&rules.redaction) {
                            redacted.push(target.to_owned());
                        }
                        continue;
                    }
                    _ => continue,
                };
                messages.push(Message {
                    id,
                    sender: clean(sender.as_str(), 255, false),
                    body,
                });
            }
            joined.push(RoomUpdate {
                id,
                name: clean(&name, 255, false),
                reset: changed.timeline.limited,
                messages,
                redacted,
            });
        }
        let update = SyncUpdate {
            joined,
            left: response.rooms.left.into_keys().collect(),
        };
        if updates.send(Ok(update)).await.is_err() {
            return;
        }
    }
}

fn clean(value: &str, limit: usize, multiline: bool) -> String {
    value
        .chars()
        .filter_map(|ch| match ch {
            '\n' if multiline => Some('\n'),
            '\r' | '\t' | '\n' => Some(' '),
            ch if ch.is_control() => None,
            ch => Some(ch),
        })
        .take(limit)
        .collect()
}
