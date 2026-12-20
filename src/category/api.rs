//! `api/CategoryLibrary/*`.
use super::*;
use crate::abstracts::api::{api_error, FnApi};
use crate::server::apis::register;

fn id(data: &Value) -> Value { data.get("category_id").filter(|v| !v.is_null()).or_else(|| data.get("categoryId")).cloned().unwrap_or(Value::Null) }

pub fn register_apis() -> Result<(), String> {
    register(FnApi::get("category-library/list", "category_library_list", |_| async move { library_payload().await }))?;
    register(FnApi::post("category-library/get", "category_library_get", |data| async move {
        match entry(js::to_string(&id(&data)).as_str()) { Some(category) => json!({"category": category}), None => api_error("category not found") }
    }))?;
    register(FnApi::post("category-library/save", "category_library_save", |data| async move {
        match save_entry(&data) { Ok(category) => json!({"category": category}), Err(error) => api_error(error.to_string()) }
    }))?;
    register(FnApi::post("category-library/delete", "category_library_delete", |data| async move {
        match delete_entry(&id(&data)) { Ok(result) => result, Err(error) => api_error(error.to_string()) }
    }))?;
    register(FnApi::post("category-library/activate", "category_library_activate", |data| async move {
        match activate(&id(&data)).await { Ok(category) => json!({"category": category}), Err(error) => api_error(error.to_string()) }
    }))?;
    register(FnApi::post("category-library/refresh", "category_library_refresh", |data| async move {
        let client = crate::twitch::client();
        match refresh(&id(&data), client.as_deref()).await { Ok(category) => json!({"category": category}), Err(error) => api_error(error.to_string()) }
    }))?;
    register(FnApi::post("category-library/import-website", "category_library_import_website", |data| async move {
        match remote::import_website(&data).await { Ok(summary) => summary, Err(error) => api_error(error.to_string()) }
    }))
}
