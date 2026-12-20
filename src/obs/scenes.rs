//! Operations on the stored scene data (TS OBSClient: `applyProgramScene`, `applySceneItemEnabled`,
//! `getSceneItemById/ByUuid`, the `switching` marks). The data is the JSON the panel receives:
//! `[canvas{scenes: [scene{items: [item{children}]}]}]`.
use serde_json::Value;

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> { value.get(key).and_then(Value::as_str) }

/// Scene matching the identifier: by uuid when one is given, otherwise by name.
fn matches(scene: &Value, uuid: &str, name: &str) -> bool {
    if uuid.is_empty() { text(scene, "name") == Some(name) } else { text(scene, "uuid") == Some(uuid) }
}

pub fn scenes_mut(data: &mut [Value]) -> impl Iterator<Item = &mut Value> {
    data.iter_mut().filter_map(|canvas| canvas.get_mut("scenes").and_then(Value::as_array_mut)).flatten()
}

/// Marks the scene as the live one of the canvas that contains it; whether anything changed.
pub fn apply_program_scene(data: &mut [Value], uuid: &str, name: &str) -> bool {
    if uuid.is_empty() && name.is_empty() { return false; }
    let mut changed = false;
    for canvas in data.iter_mut() {
        let Some(scenes) = canvas.get_mut("scenes").and_then(Value::as_array_mut) else { continue };
        if !scenes.iter().any(|scene| matches(scene, uuid, name)) { continue; }
        for scene in scenes {
            let active = matches(scene, uuid, name);
            if scene.get("active").is_some_and(crate::macros::js::truthy) != active {
                scene["active"] = Value::Bool(active);
                changed = true;
            }
        }
    }
    changed
}

/// Whether the scene is the live one of its canvas.
pub fn is_live(data: &[Value], uuid: &str, name: &str) -> bool {
    data.iter().filter_map(|canvas| canvas.get("scenes").and_then(Value::as_array)).flatten()
        .any(|scene| matches(scene, uuid, name) && scene.get("active").is_some_and(crate::macros::js::truthy))
}

/// Sets `switching` on every scene: true for the one a transition is going to.
pub fn mark_switching(data: &mut [Value], target: Option<&(String, String)>) {
    for scene in scenes_mut(data) {
        let switching = target.is_some_and(|(uuid, name)| if uuid.is_empty() { text(scene, "name") == Some(name) } else { text(scene, "uuid") == Some(uuid) });
        scene["switching"] = Value::Bool(switching);
    }
}

fn visit(item: &mut Value, owner_uuid: Option<&str>, owner_name: Option<&str>, scene: (&str, &str), id: i64, enabled: bool) -> bool {
    let parent_uuid = text(item, "parentSceneUuid").or(owner_uuid).map(str::to_owned);
    let parent_name = text(item, "parentSceneName").or(owner_name).map(str::to_owned);
    let (uuid, name) = scene;
    let in_scene = (!uuid.is_empty() && parent_uuid.as_deref() == Some(uuid)) || (uuid.is_empty() && !name.is_empty() && parent_name.as_deref() == Some(name));
    let item_id = item.get("sceneItemId").or_else(|| item.get("id")).and_then(Value::as_i64);
    let mut changed = false;
    if item_id == Some(id) && in_scene {
        item["sceneItemEnabled"] = Value::Bool(enabled);
        item["enabled"] = Value::Bool(enabled);
        changed = true;
    }
    if let Some(children) = item.get_mut("children").and_then(Value::as_array_mut) {
        for child in children { changed |= visit(child, None, None, scene, id, enabled); }
    }
    changed
}

/// Applies a `SceneItemEnableStateChanged`. The same item can appear as a top-level item of its
/// scene and as a child of groups or nested scenes, so every occurrence is updated.
pub fn apply_item_enabled(data: &mut [Value], scene_uuid: &str, scene_name: &str, item_id: i64, enabled: bool) -> bool {
    let mut changed = false;
    for scene in scenes_mut(data) {
        let (uuid, name) = (text(scene, "uuid").map(str::to_owned), text(scene, "name").map(str::to_owned));
        if let Some(items) = scene.get_mut("items").and_then(Value::as_array_mut) {
            for item in items { changed |= visit(item, uuid.as_deref(), name.as_deref(), (scene_uuid, scene_name), item_id, enabled); }
        }
    }
    changed
}

/// TS `getSceneItemById`: a top-level item of a scene (of the given scene when a uuid is given).
pub fn item_by_id(data: &[Value], scene_uuid: &str, item_id: i64) -> Option<Value> {
    data.iter().filter_map(|canvas| canvas.get("scenes").and_then(Value::as_array)).flatten()
        .filter(|scene| scene_uuid.is_empty() || text(scene, "uuid") == Some(scene_uuid))
        .filter_map(|scene| scene.get("items").and_then(Value::as_array)).flatten()
        .find(|item| item.get("sceneItemId").or_else(|| item.get("id")).and_then(Value::as_i64) == Some(item_id)).cloned()
}

#[allow(dead_code)]
/// TS `getSceneItemByUuid`: the item with its `scene` and `canvas` attached.
pub fn item_by_uuid(data: &[Value], uuid: &str, canvas_uuid: Option<&str>) -> Option<Value> {
    for canvas in data {
        if canvas_uuid.is_some_and(|wanted| text(canvas, "uuid") != Some(wanted)) { continue; }
        for scene in canvas.get("scenes").and_then(Value::as_array).into_iter().flatten() {
            for item in scene.get("items").and_then(Value::as_array).into_iter().flatten() {
                if text(item, "uuid") != Some(uuid) { continue; }
                let mut item = item.clone();
                item["scene"] = scene.clone();
                item["canvas"] = canvas.clone();
                return Some(item);
            }
        }
    }
    None
}

/// lodash `_.merge` for the audio updates: objects merge recursively, anything else replaces.
pub fn merge(target: &mut Value, source: &Value) {
    match (target, source) {
        (Value::Object(target), Value::Object(source)) => for (key, value) in source {
            match target.get_mut(key) { Some(existing) => merge(existing, value), None => { target.insert(key.clone(), value.clone()); } }
        },
        (target, source) => *target = source.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn data() -> Vec<Value> {
        vec![json!({"uuid": "c1", "scenes": [
            {"uuid": "s1", "name": "Main", "active": true, "items": [
                {"sceneItemId": 1, "uuid": "u1", "enabled": true, "sceneItemEnabled": true, "children": []},
                {"sceneItemId": 2, "uuid": "g", "children": [{"sceneItemId": 5, "uuid": "u5", "parentSceneName": "Group", "children": []}]},
            ]},
            {"uuid": "s2", "name": "Other", "active": false, "items": [{"sceneItemId": 1, "uuid": "u9", "children": []}]},
        ]}), json!({"uuid": "c2", "scenes": [{"uuid": "v1", "name": "Vertical", "active": true, "items": []}]})]
    }

    #[test]
    fn the_program_scene_changes_only_its_canvas() {
        let mut data = data();
        assert!(apply_program_scene(&mut data, "s2", ""));
        assert_eq!((data[0]["scenes"][0]["active"].clone(), data[0]["scenes"][1]["active"].clone(), data[1]["scenes"][0]["active"].clone()), (json!(false), json!(true), json!(true)));
        assert!(!apply_program_scene(&mut data, "", "Other"), "already live");
        assert!(!apply_program_scene(&mut data, "missing", ""));
        assert!(apply_program_scene(&mut data, "", "Main") && is_live(&data, "", "Main") && !is_live(&data, "s2", ""));
    }

    #[test]
    fn switching_marks_the_target_scene() {
        let mut data = data();
        mark_switching(&mut data, Some(&("s2".to_owned(), String::new())));
        assert_eq!((data[0]["scenes"][0]["switching"].clone(), data[0]["scenes"][1]["switching"].clone()), (json!(false), json!(true)));
        mark_switching(&mut data, None);
        assert_eq!(data[0]["scenes"][1]["switching"], false);
    }

    #[test]
    fn enable_state_follows_the_scene_item_only_in_its_scene() {
        let mut data = data();
        assert!(apply_item_enabled(&mut data, "s1", "Main", 1, false));
        assert_eq!(data[0]["scenes"][0]["items"][0]["enabled"], false);
        assert!(data[0]["scenes"][1]["items"][0].get("enabled").is_none(), "item 1 of another scene is untouched");
        assert!(apply_item_enabled(&mut data, "", "Group", 5, true), "children use their parent scene");
        assert_eq!(data[0]["scenes"][0]["items"][1]["children"][0]["sceneItemEnabled"], true);
        assert!(!apply_item_enabled(&mut data, "s1", "Main", 99, true));
    }

    #[test]
    fn items_are_found_by_id_and_uuid() {
        let data = data();
        assert_eq!(item_by_id(&data, "s2", 1).unwrap()["uuid"], "u9");
        assert_eq!(item_by_id(&data, "", 1).unwrap()["uuid"], "u1");
        let found = item_by_uuid(&data, "u9", None).unwrap();
        assert_eq!((found["scene"]["name"].clone(), found["canvas"]["uuid"].clone()), (json!("Other"), json!("c1")));
        assert!(item_by_uuid(&data, "u9", Some("c2")).is_none());
    }

    #[test]
    fn merge_is_deep_for_objects() {
        let mut target = json!({"volume": {"inputVolumeMul": 1, "inputVolumeDb": 0}, "muted": false});
        merge(&mut target, &json!({"volume": {"inputVolumeMul": 0.5}}));
        merge(&mut target, &json!({"balance": 0.5}));
        assert_eq!(target, json!({"volume": {"inputVolumeMul": 0.5, "inputVolumeDb": 0}, "muted": false, "balance": 0.5}));
    }
}
