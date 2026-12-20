//! Polls and predictions (TS event_sub/PollPredictionEvent.ts and the progress/lock wrappers).
//! Nested objects hold what TS macros saw: the Twurple getters that pass the `twitchEventKeys` whitelist.
use super::*;

fn field(value: &Value) -> Value { value.clone() }

/// Choices of a poll that has just begun: `id` and `title`.
pub(super) fn poll_begin_choices(payload: &Value, object: &mut Map<String, Value>) {
    object.insert("choices".into(), Value::Array(payload["choices"].as_array().into_iter().flatten().map(|choice| json!({"id": field(&choice["id"]), "title": field(&choice["title"])})).collect()));
}

/// Choices once votes exist: progress and end.
pub(super) fn poll_choices(payload: &Value, object: &mut Map<String, Value>) {
    object.insert("choices".into(), Value::Array(payload["choices"].as_array().into_iter().flatten().map(|choice| json!({
        "id": field(&choice["id"]), "title": field(&choice["title"]), "channelPointsVotes": field(&choice["channel_points_votes"]), "totalVotes": field(&choice["votes"]),
    })).collect()));
}

/// Outcome of a prediction that has just begun: `id`, `title` and `color`.
fn begin_outcome(outcome: &Value) -> Value { json!({"id": field(&outcome["id"]), "title": field(&outcome["title"]), "color": field(&outcome["color"])}) }

/// Outcome with its numbers; the predictors only keep who they are (the points are not macro fields).
fn outcome(outcome: &Value) -> Value {
    let mut result = begin_outcome(outcome);
    result["users"] = field(&outcome["users"]);
    result["channelPoints"] = field(&outcome["channel_points"]);
    result["topPredictors"] = Value::Array(outcome["top_predictors"].as_array().into_iter().flatten()
        .map(|predictor| json!({"userId": field(&predictor["user_id"]), "userName": field(&predictor["user_login"]), "userDisplayName": field(&predictor["user_name"])})).collect());
    result
}

pub(super) fn prediction_begin_outcomes(payload: &Value, object: &mut Map<String, Value>) {
    object.insert("outcomes".into(), Value::Array(payload["outcomes"].as_array().into_iter().flatten().map(begin_outcome).collect()));
}

pub(super) fn prediction_outcomes(payload: &Value, object: &mut Map<String, Value>) {
    object.insert("outcomes".into(), Value::Array(payload["outcomes"].as_array().into_iter().flatten().map(outcome).collect()));
}

/// The end of a prediction also names the winner (`null` when there is none).
pub(super) fn prediction_end_outcomes(payload: &Value, object: &mut Map<String, Value>) {
    prediction_outcomes(payload, object);
    let winner = payload["winning_outcome_id"].as_str().filter(|id| !id.is_empty())
        .and_then(|id| payload["outcomes"].as_array().and_then(|outcomes| outcomes.iter().find(|candidate| candidate["id"] == id))).map(outcome);
    object.insert("winningOutcome".into(), winner.unwrap_or(Value::Null));
}

/// The macro a poll/prediction event runs, by what happened (TS `PollPredictionEvent.handle`).
fn config_for(kind: &str, payload: &Value) -> Option<&'static str> {
    let status = payload["status"].as_str().unwrap_or_default();
    match (kind, status) {
        ("channel.poll.begin", _) => Some("event_twitch_poll_begin"),
        ("channel.poll.end", "completed") => Some("event_twitch_poll_completed"),
        ("channel.poll.end", "archived" | "terminated") => Some("event_twitch_poll_terminated"),
        ("channel.prediction.begin", _) => Some("event_twitch_prediction_begin"),
        ("channel.prediction.end", "resolved") => Some("event_twitch_prediction_resolved"),
        ("channel.prediction.end", "canceled") => Some("event_twitch_prediction_canceled"),
        ("channel.prediction.end", _) => Some("event_twitch_prediction_finished"),
        _ => None,
    }
}

/// Begin and end of polls and predictions. A begin also stores the event as `twitch_poll` / `twitch_prediction`
/// (TS stored `{}`: its sanitizer only walked own properties, which Twurple events do not have).
pub(super) fn poll_prediction(event: &'static Event, payload: Value, event_uuid: String) -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async move {
        if payload["broadcaster_user_login"].as_str().unwrap_or_default().is_empty() { return Ok(()); }
        let Some(config) = config_for(event.kind, &payload) else { return Ok(()) };
        let object = event_object(event, &payload);
        let variable = match event.kind { "channel.poll.begin" => Some("twitch_poll"), "channel.prediction.begin" => Some("twitch_prediction"), _ => None };
        if let Some(variable) = variable {
            if let Err(error) = crate::variables::set(variable, object.clone(), false).await { log::warn(&format!("could not store {variable}: {error:#}")); }
        }
        trigger_configured_event(config, macro_variables(object, &event_uuid), Some(interaction_name(config))).await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_status_picks_the_macro() {
        let end = |kind: &str, status: &str| config_for(kind, &json!({"status": status}));
        assert_eq!(end("channel.poll.end", "completed"), Some("event_twitch_poll_completed"));
        assert_eq!((end("channel.poll.end", "archived"), end("channel.poll.end", "terminated")), (Some("event_twitch_poll_terminated"), Some("event_twitch_poll_terminated")));
        assert_eq!(end("channel.poll.end", "active"), None);
        assert_eq!(end("channel.prediction.end", "resolved"), Some("event_twitch_prediction_resolved"));
        assert_eq!(end("channel.prediction.end", "canceled"), Some("event_twitch_prediction_canceled"));
        assert_eq!(end("channel.prediction.end", "locked"), Some("event_twitch_prediction_finished"), "anything else is finished");
        assert_eq!(end("channel.poll.begin", ""), Some("event_twitch_poll_begin"));
    }

    #[test]
    fn choices_carry_votes_only_after_the_start() {
        let payload = json!({"choices": [{"id": "1", "title": "A", "votes": 3, "channel_points_votes": 2, "bits_votes": 0}]});
        let (mut begin, mut progress) = (Map::new(), Map::new());
        poll_begin_choices(&payload, &mut begin);
        poll_choices(&payload, &mut progress);
        assert_eq!(begin["choices"], json!([{"id": "1", "title": "A"}]));
        assert_eq!(progress["choices"], json!([{"id": "1", "title": "A", "channelPointsVotes": 2, "totalVotes": 3}]));
    }

    #[test]
    fn prediction_outcomes_and_winner() {
        let payload = json!({"winning_outcome_id": "o2", "outcomes": [
            {"id": "o1", "title": "Yes", "color": "blue", "users": 2, "channel_points": 100, "top_predictors": [{"user_id": "1", "user_login": "a", "user_name": "A", "channel_points_used": 50, "channel_points_won": null}]},
            {"id": "o2", "title": "No", "color": "pink", "users": 1, "channel_points": 10, "top_predictors": []}]});
        let mut object = Map::new();
        prediction_end_outcomes(&payload, &mut object);
        assert_eq!(object["outcomes"][0]["topPredictors"], json!([{"userId": "1", "userName": "a", "userDisplayName": "A"}]));
        assert_eq!(object["winningOutcome"], json!({"id": "o2", "title": "No", "color": "pink", "users": 1, "channelPoints": 10, "topPredictors": []}));
        let mut none = Map::new();
        prediction_end_outcomes(&json!({"winning_outcome_id": "", "outcomes": []}), &mut none);
        assert_eq!(none["winningOutcome"], Value::Null);
        let mut begin = Map::new();
        prediction_begin_outcomes(&payload, &mut begin);
        assert_eq!(begin["outcomes"][0], json!({"id": "o1", "title": "Yes", "color": "blue"}));
    }
}
