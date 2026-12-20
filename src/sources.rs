//! OBS source filters and transforms per category (TS SourceHelper, `api/Sources/*`). They are
//! stored in the category library (`obs_filters`); `update` applies the active category's to OBS,
//! `save` reads the current ones from OBS into the active category.
use crate::{abstracts::api::{api_error, FnApi}, category, config::settings, internal::log, macros::js, obs, server::{apis::register, registry}};
use serde_json::{json, Map, Value};
use std::sync::{LazyLock, Mutex};

static CURRENT: LazyLock<Mutex<Value>> = LazyLock::new(|| Mutex::new(json!({"sources": {}})));

/// TS `getSourceFilters`.
pub fn current() -> Value { CURRENT.lock().unwrap_or_else(|e| e.into_inner()).clone() }

fn set_current(sources: Value) {
    let value = json!({"sources": sources});
    *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = value.clone();
    registry::notify("notify_source_update", value);
}

fn obs_id_of(source: &Value) -> String {
    ["obs_id", "obsId", "obs"].iter().find_map(|key| source.get(*key).filter(|v| !v.is_null())).map_or("default".to_owned(), js::to_string)
}

/// TS `parseFilterConfig`: the config may be stored as a JSON string.
fn filter_config(config: &Value) -> Result<Value, serde_json::Error> {
    match config { Value::String(text) => serde_json::from_str(text), Value::Null => Ok(json!({})), other => Ok(other.clone()) }
}

/// A transform without bounds must not send the (default) bounds fields.
fn strip_empty_bounds(config: &mut Value) {
    if config["boundsType"] != "OBS_BOUNDS_NONE" { return; }
    if let Some(map) = config.as_object_mut() { for key in ["boundsAlignment", "boundsHeight", "boundsWidth", "boundsType"] { map.remove(key); } }
}

/// TS `updateSourceFilters`.
pub async fn update() {
    log::debug("update source filters");
    if !js::truthy(&settings::section("category_library")["enabled"]) { return set_current(json!({})); }
    let Some((active, source)) = category::active_filter_source() else {
        log::warn("source filter update skipped: category library has no active category");
        return set_current(json!({}));
    };
    if let Some(source) = source.as_ref().filter(|source| source["category_id"] != active["category_id"]) {
        log::regular(&format!("category library OBS filters: {} has no filters, using fallback {} ({})", js::to_string(&active["name"]), js::to_string(&source["name"]), js::to_string(&source["category_id"])));
    }
    let sources = source.map_or_else(|| json!({}), |source| source["obs_filters"].clone());
    set_current(sources.clone());
    if obs::connected_names().is_empty() { return; }
    for (uuid, database_source) in sources.as_object().into_iter().flatten() {
        let obs_id = obs_id_of(database_source);
        let (Some(item), Some(socket)) = (obs::item_by_uuid(uuid, &obs_id, None), obs::socket(&obs_id)) else { continue };
        for (filter_name, filter) in database_source["filters"].as_object().into_iter().flatten() {
            let result: Result<(), String> = async {
                let mut config = filter_config(&filter["config"]).map_err(|error| error.to_string())?;
                strip_empty_bounds(&mut config);
                if filter_name.starts_with("Source|") {
                    if filter_name == "Source|Transform" {
                        socket.call("SetSceneItemTransform", Some(json!({"sceneUuid": item["scene"]["uuid"], "sceneItemId": item["id"], "sceneItemTransform": config}))).await.map_err(|e| e.to_string())?;
                    }
                    return Ok(());
                }
                if let Some(map) = config.as_object_mut() { map.remove("shader_file_name"); }
                let index = ["index", "sourceIndex"].iter().find_map(|key| filter.get(*key).filter(|v| !v.is_null())).cloned().unwrap_or(json!(0));
                socket.call("SetSourceFilterIndex", Some(json!({"sourceUuid": uuid, "filterName": filter_name, "filterIndex": index}))).await.map_err(|e| e.to_string())?;
                socket.call("SetSourceFilterSettings", Some(json!({"sourceUuid": uuid, "filterName": filter_name, "filterSettings": config}))).await.map_err(|e| e.to_string())?;
                Ok(())
            }.await;
            if let Err(error) = result { log::warn(&format!("obs source filter update failed ({obs_id}):")); log::warn(&error); }
        }
    }
}

/// TS `addSource`: remembers a source in the active category.
async fn add(name: &str, uuid: &str, obs_id: &str) -> Value {
    log::regular(&format!("add source locally: {name} [{uuid}] ({obs_id})"));
    if !js::truthy(&settings::section("category_library")["enabled"]) { return json!({"success": false, "error": "category library is disabled"}); }
    let Some(entry) = category::active_entry() else { return json!({"success": false, "error": "no active category"}) };
    let mut filters = if entry["obs_filters"].is_object() { entry["obs_filters"].clone() } else { json!({}) };
    if !filters[uuid].is_object() { filters[uuid] = json!({"name": name, "obs_id": obs_id, "filters": {}}); }
    filters[uuid]["name"] = json!(name);
    filters[uuid]["obs_id"] = json!(obs_id);
    if !filters[uuid]["filters"].is_object() { filters[uuid]["filters"] = json!({}); }
    match category::set_active_obs_filters(&filters) { Ok(_) => json!({"success": true, "local": true}), Err(error) => json!({"error": error.to_string()}) }
}

/// Every source of the scenes, once: `(uuid, name, connection)`. Groups are searched too.
fn collect_sources(connections: &[String]) -> Vec<(String, String, String)> {
    fn collect(items: &[Value], connection: &str, found: &mut Vec<(String, String, String)>) {
        for item in items {
            let uuid = ["uuid", "sourceUuid"].iter().find_map(|key| item.get(*key).filter(|v| !v.is_null())).map(js::to_string).unwrap_or_default().trim().to_owned();
            if !uuid.is_empty() && !found.iter().any(|(known, ..)| *known == uuid) {
                let name = ["name", "sourceName"].iter().find_map(|key| item.get(*key).filter(|v| !v.is_null())).map_or(uuid.clone(), js::to_string);
                found.push((uuid, name, connection.to_owned()));
            }
            if let Some(children) = item["children"].as_array() { collect(children, connection, found); }
        }
    }
    let mut found = Vec::new();
    for connection in connections {
        for canvas in obs::scene_data(connection) {
            for scene in canvas["scenes"].as_array().into_iter().flatten() { collect(scene["items"].as_array().map_or(&[], Vec::as_slice), connection, &mut found); }
        }
    }
    found
}

/// TS `saveSourceFilters`: reads the filters and transforms of every source from OBS.
async fn save() -> Result<(), String> {
    log::debug("save source filters");
    if obs::connected_names().is_empty() { return Ok(()); }
    let connections = obs::connection_names();
    for connection in &connections { obs::fetch_items(connection).await.map_err(|e| e.to_string())?; }
    if !js::truthy(&settings::section("category_library")["enabled"]) { log::warn("save source filters skipped: category library is disabled"); return Ok(()); }
    let mut saved = Map::new();
    for (uuid, name, preferred) in collect_sources(&connections) {
        let obs_id = if obs::item_by_uuid(&uuid, &preferred, None).is_some() { Some(preferred) } else { connections.iter().find(|c| obs::item_by_uuid(&uuid, c, None).is_some()).cloned() };
        let Some(obs_id) = obs_id else { continue };
        let (Some(socket), Some(item)) = (obs::socket(&obs_id), obs::item_by_uuid(&uuid, &obs_id, None)) else { continue };
        let listed = socket.call("GetSourceFilterList", Some(json!({"sourceUuid": uuid}))).await.map_err(|e| e.to_string())?;
        let mut filters = Map::new();
        for filter in listed["filters"].as_array().into_iter().flatten() {
            filters.insert(js::to_string(&filter["filterName"]), json!({"config": filter["filterSettings"], "sourceIndex": filter["filterIndex"]}));
        }
        filters.insert("Source|Transform".into(), json!({"config": item["transform"], "sourceIndex": 0}));
        saved.insert(uuid, json!({"name": name, "obs_id": obs_id, "filters": filters}));
    }
    let saved = Value::Object(saved);
    category::set_active_obs_filters(&saved).map_err(|e| e.to_string())?;
    set_current(saved);
    Ok(())
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::get("sources/add", "add_source", |data| async move {
        let text = |keys: &[&str]| keys.iter().find_map(|key| data.get(*key).filter(|v| !v.is_null())).map(js::to_string).unwrap_or_default().trim().to_owned();
        let (name, uuid) = (text(&["name"]), text(&["uuid"]));
        let obs_id = Some(text(&["obs_id", "obsId", "connection"])).filter(|id| !id.is_empty()).unwrap_or_else(|| "default".to_owned());
        if name.is_empty() || uuid.is_empty() { return json!({"success": false, "error": "name and uuid are required"}); }
        let result = add(&name, &uuid, &obs_id).await;
        update().await;
        registry::notify("notify_source_update", current());
        json!({"success": true, "result": result, "sources": current()})
    }))?;
    register(FnApi::get("sources/refresh", "refresh_sources", |_| async move {
        update().await;
        registry::notify("notify_source_update", current());
        current()
    }))?;
    register(FnApi::get("sources/save", "save_sources", |_| async move {
        if let Err(error) = save().await { return api_error(error); }
        registry::notify("notify_source_update", current());
        current()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configs_come_as_objects_or_json_strings() {
        assert_eq!(filter_config(&json!("{\"a\":1}")).unwrap(), json!({"a": 1}));
        assert_eq!(filter_config(&Value::Null).unwrap(), json!({}));
        assert!(filter_config(&json!("nope")).is_err());
    }

    #[test]
    fn empty_bounds_are_not_sent() {
        let mut config = json!({"boundsType": "OBS_BOUNDS_NONE", "boundsWidth": 1, "boundsHeight": 1, "boundsAlignment": 0, "positionX": 5});
        strip_empty_bounds(&mut config);
        assert_eq!(config, json!({"positionX": 5}));
        let mut stretched = json!({"boundsType": "OBS_BOUNDS_STRETCH", "boundsWidth": 1});
        strip_empty_bounds(&mut stretched);
        assert_eq!(stretched["boundsWidth"], 1);
    }

    #[test]
    fn the_obs_id_has_fallbacks() {
        assert_eq!(obs_id_of(&json!({"obsId": "x"})), "x");
        assert_eq!(obs_id_of(&json!({})), "default");
    }
}
