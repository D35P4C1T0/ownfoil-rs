//! Upstream GraphQL contract executed by async-graphql, including validation and introspection.
use super::{
    AppState,
    auth::extract_basic_auth,
    error::ApiError,
    graph_data::{GraphData, select, select_titles},
};
use async_graphql::{
    Name, Request, Value as GqlValue,
    dynamic::{
        Enum, EnumItem, Field, FieldFuture, FieldValue, InputObject, InputValue, Object, Scalar,
        Schema, TypeRef,
    },
};
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use axum_extra::extract::CookieJar;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, LazyLock};

#[derive(Clone)]
struct Context {
    state: AppState,
    data: GraphData,
    can_shop: bool,
    sql_apps: bool,
}
static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    build_schema().unwrap_or_else(|error| panic!("Invalid GraphQL contract: {error}"))
});

#[allow(clippy::option_if_let_else)] // Recursive syntax parsing reads directly as grammar cases.
fn type_ref(raw: &str) -> TypeRef {
    if let Some(raw) = raw.strip_suffix('!') {
        TypeRef::NonNull(Box::new(type_ref(raw)))
    } else if let Some(raw) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        TypeRef::List(Box::new(type_ref(raw)))
    } else {
        TypeRef::named(raw)
    }
}
fn input_value(field: &Value) -> InputValue {
    let mut input = InputValue::new(
        field["name"].as_str().unwrap_or_default(),
        type_ref(field["type"].as_str().unwrap_or("String")),
    );
    if let Some(value) = field.get("default") {
        if !value.is_null() {
            if let Ok(mut value) = GqlValue::from_json(value.clone()) {
                if matches!(
                    field["type"].as_str(),
                    Some("OrderField!" | "OrderDirection!" | "ImageSize!")
                ) {
                    if let GqlValue::String(name) = value {
                        value = GqlValue::Enum(Name::new(name));
                    }
                }
                input = input.default_value(value);
            }
        }
    }
    input
}
fn is_simple_field(owner: &str, property: &str) -> bool {
    !matches!(owner, "Query" | "Mutation")
        && !matches!(
            (owner, property),
            (
                "Title",
                "apps"
                    | "availableVersions"
                    | "availableDlc"
                    | "ncaKey"
                    | "icon"
                    | "banner"
                    | "screenshots"
            ) | ("App", "files" | "title" | "titledb" | "versions")
                | ("TitledbDlc", "titledb")
                | ("File", "apps" | "library")
                | ("Task", "children")
        )
}

fn convert_ref<'a>(value: &'a Value, raw: &str) -> FieldValue<'a> {
    if value.is_null() {
        return FieldValue::NULL;
    }
    let raw = raw.trim_end_matches('!');
    if let Some(inner) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return FieldValue::list(
            value.as_array().into_iter().flatten().map(|v| convert_ref(v, inner)),
        );
    }
    if matches!(raw, "String" | "ID" | "Boolean" | "Int" | "BigInt" | "Float") {
        return FieldValue::value(match value {
            Value::String(s) => GqlValue::String(s.clone()),
            Value::Bool(b) => GqlValue::Boolean(*b),
            Value::Number(n) => GqlValue::Number(n.clone()),
            _ => GqlValue::Null,
        });
    }
    if let Some(s) = value.as_str() {
        return FieldValue::value(GqlValue::Enum(Name::new(s)));
    }
    FieldValue::borrowed_any(value)
}

fn build_schema() -> anyhow::Result<Schema> {
    let contract: Vec<Value> = serde_json::from_str(include_str!("graphql_contract.json"))?;
    let mut schema =
        Schema::build("Query", Some("Mutation"), None).limit_depth(15).limit_complexity(50_000);
    schema = schema.register(Scalar::new("BigInt").validator(
        |v| matches!(v,GqlValue::Number(n) if n.as_i64().is_some() || n.as_u64().is_some()),
    ));
    for item in &contract {
        let name = item["name"].as_str().unwrap_or_default();
        let fields = item["fields"].as_array().context("missing contract fields")?;
        match item["kind"].as_str() {
            Some("enum") => {
                let mut enumeration = Enum::new(name);
                for field in fields {
                    enumeration =
                        enumeration.item(EnumItem::new(field["name"].as_str().unwrap_or_default()));
                }
                schema = schema.register(enumeration);
            }
            Some("input") => {
                let mut input = InputObject::new(name);
                for field in fields {
                    input = input.field(input_value(field));
                }
                schema = schema.register(input);
            }
            _ => {
                let mut object =
                    Object::new(name).description(item["description"].as_str().unwrap_or_default());
                for definition in fields {
                    object = object.field(build_object_field(name, definition));
                }
                schema = schema.register(object);
            }
        }
    }
    Ok(schema.finish()?)
}

fn build_object_field(name: &str, definition: &Value) -> Field {
    let field_name = definition["name"].as_str().unwrap_or_default().to_string();
    let owner: Arc<str> = Arc::from(name);
    let property: Arc<str> = Arc::from(field_name.as_str());
    let result_type = definition["type"].as_str().unwrap_or("String").to_string();
    let field_type: Arc<str> = Arc::from(result_type.as_str());
    let simple = is_simple_field(&owner, &property);
    let mut field = Field::new(field_name, type_ref(&result_type), move |ctx| {
        if simple {
            let val = ctx
                .parent_value
                .try_downcast_ref::<Value>()
                .ok()
                .and_then(|parent| parent.get(&*property))
                .filter(|v| !v.is_null())
                .map(|v| convert_ref(v, &field_type));
            return FieldFuture::Value(val);
        }
        if &*owner == "App" && matches!(&*property, "titledb" | "title") {
            if let Ok(parent) = ctx.parent_value.try_downcast_ref::<Value>() {
                if parent.get("_shallow") == Some(&Value::Bool(true))
                    || (&*property == "title"
                        && parent.get("_parentUnavailable") == Some(&Value::Bool(true)))
                {
                    return FieldFuture::Value(None);
                }
                let cached_key = if &*property == "titledb" { "_titledb" } else { "_title" };
                if let Some(val) = parent.get(cached_key) {
                    if val.is_null() {
                        return FieldFuture::Value(None);
                    }
                    if val.get("_shallow") == Some(&Value::Bool(true)) {
                        return FieldFuture::Value(Some(FieldValue::borrowed_any(val)));
                    }
                }
            }
        }
        let owner = Arc::clone(&owner);
        let property = Arc::clone(&property);
        let field_type = Arc::clone(&field_type);
        FieldFuture::new(async move {
            const NULL: Value = Value::Null;
            let context = ctx.data::<Context>()?;
            let is_query_apps = &*owner == "Query" && matches!(&*property, "apps" | "app");
            let args = if ctx.args.is_empty() && !is_query_apps {
                Value::Null
            } else {
                let mut args = Value::Object(
                    ctx.args
                        .iter()
                        .map(|(key, value)| Ok((key.to_string(), value.deserialize::<Value>()?)))
                        .collect::<async_graphql::Result<_>>()?,
                );
                if is_query_apps {
                    let root = ctx.look_ahead();
                    let items = if &*property == "apps" { root.field("items") } else { root };
                    args["_wantItems"] = json!(&*property == "app" || items.exists());
                    args["_wantFiles"] = json!(items.field("files").exists());
                    args["_wantTitle"] = json!(items.field("title").exists());
                    args["_wantTitledb"] = json!(items.field("titledb").exists());
                    args["_wantVersions"] = json!(items.field("versions").exists());
                    args["_wantDownloads"] = json!(
                        ["downloadUrl", "downloadSize", "downloadExtension", "addedAt"]
                            .iter()
                            .any(|field| items.field(field).exists())
                    );
                    args["_wantMedia"] = json!(["title", "titledb"].iter().any(|parent| {
                        ["icon", "banner", "screenshots"]
                            .iter()
                            .any(|field| items.field(parent).field(field).exists())
                    }));
                }
                args
            };
            let parent = ctx.parent_value.try_downcast_ref::<Value>().unwrap_or(&NULL);
            let value = resolve(context, &owner, &property, parent, &args)
                .await
                .map_err(|e| async_graphql::Error::new(e.to_string()))?;
            Ok((!value.is_null()).then(|| convert(value, &field_type)))
        })
    });
    if let Some(args) = definition["args"].as_array() {
        for arg in args {
            field = field.argument(input_value(arg));
        }
    }
    if let Some(description) = definition["description"].as_str() {
        field = field.description(description);
    }
    field
}
use anyhow::{Context as _, bail, ensure};
fn convert(value: Value, raw: &str) -> FieldValue<'static> {
    if value.is_null() {
        return FieldValue::NULL;
    }
    let raw = raw.trim_end_matches('!');
    if let Some(inner) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return FieldValue::list(
            value.as_array().into_iter().flatten().cloned().map(|value| convert(value, inner)),
        );
    }
    if matches!(raw, "String" | "ID" | "Boolean" | "Int" | "BigInt" | "Float") {
        return FieldValue::value(GqlValue::from_json(value).unwrap_or(GqlValue::Null));
    }
    if value.is_string() {
        return FieldValue::value(GqlValue::Enum(Name::new(value.as_str().unwrap_or_default())));
    }
    FieldValue::owned_any(value)
}
#[allow(clippy::too_many_lines)] // Keep relationship hydration and authorization in one dispatch.
async fn resolve(
    ctx: &Context,
    owner: &str,
    field: &str,
    parent: &Value,
    args: &Value,
) -> anyhow::Result<Value> {
    let data = &ctx.data;
    if owner == "Mutation" {
        return mutate(ctx, field, args).await;
    }
    if owner == "Query" {
        if !ctx.can_shop {
            match field {
                "titles" | "apps" => return Ok(json!({"total":0,"items":[]})),
                "title" | "app" => return Ok(Value::Null),
                "stats" => {
                    let mut stats = GraphData::default().stats();
                    stats["appsByType"] = Value::Null;
                    return Ok(stats);
                }
                _ => {}
            }
        }
        if ctx.sql_apps && matches!(field, "apps" | "app") {
            let mut query_args = args.clone();
            if field == "app" {
                query_args["_id"] = args["id"].clone();
                query_args["pageSize"] = json!(1);
            }
            let page = GraphData::app_page(&ctx.state, data.can_admin, &query_args).await?;
            return Ok(if field == "app" {
                page["items"]
                    .as_array()
                    .and_then(|items| items.first())
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                page
            });
        }
        return Ok(match field {
            "titles" => select_titles(data, args, true),
            "apps" => select(&data.apps, args, "App", data, true),
            "files" => select(
                if data.can_admin { data.files.as_slice() } else { &[] },
                args,
                "File",
                data,
                true,
            ),
            "title" => data.title(&args["titleId"]),
            "app" => {
                data.apps.iter().find(|v| v["id"] == args["id"]).cloned().unwrap_or(Value::Null)
            }
            "file" => {
                if data.can_admin {
                    data.files
                        .iter()
                        .find(|v| v["id"] == args["id"])
                        .cloned()
                        .unwrap_or(Value::Null)
                } else {
                    Value::Null
                }
            }
            "libraries" => json!(if data.can_admin { data.libraries.clone() } else { Vec::new() }),
            "workers" => json!(if data.can_admin { data.workers.clone() } else { Vec::new() }),
            "tasks" => {
                if !data.can_admin {
                    return Ok(json!([]));
                }
                if let Some(name) = args["taskName"].as_str() {
                    ensure!(crate::tasks::NAMES.contains(&name), "Unknown task: {name}");
                }
                json!(
                    data.tasks
                        .iter()
                        .filter(|t| (args["status"].is_null() || t["status"] == args["status"])
                            && (args["taskName"].is_null() || t["taskName"] == args["taskName"])
                            && (args["includeChildren"] == true || t["parentId"].is_null()))
                        .take(
                            usize::try_from(args["limit"].as_i64().unwrap_or(50).clamp(1, 500))
                                .unwrap_or(50)
                        )
                        .collect::<Vec<_>>()
                )
            }
            "task" => {
                if data.can_admin {
                    data.tasks
                        .iter()
                        .find(|v| v["id"] == args["id"])
                        .cloned()
                        .unwrap_or(Value::Null)
                } else {
                    Value::Null
                }
            }
            "stats" => data.stats(),
            _ => Value::Null,
        });
    }
    // Upstream hydrates relationships only along supported paths, avoiding cycles.
    if (parent["_shallow"] == true
        && matches!(
            (owner, field),
            ("Title", "apps" | "availableVersions" | "availableDlc")
                | ("App", "files" | "title" | "titledb" | "versions")
                | ("Task", "children")
        ))
        || (parent["_filesUnavailable"] == true && owner == "App" && field == "files")
        || (parent["_parentUnavailable"] == true && owner == "App" && field == "title")
        || (parent["_backlink"] == true && owner == "File" && field == "library")
    {
        return Ok(Value::Null);
    }
    if owner == "Title" && matches!(field, "icon" | "banner" | "screenshots") {
        return Ok(super::native::images_with_local(
            parent,
            field,
            args,
            data.local_media_enabled,
            data.media.as_ref(),
        ));
    }
    match (owner,field) {
        ("Title","apps")=>{
            let selected = select(
                data.apps
                    .iter()
                    .filter(|a| a["titleId"] == parent["titleId"])
                    .cloned()
                    .collect::<Vec<_>>(),
                args,
                "App",
                data,
                false,
            );
            let mut rows = selected.as_array().cloned().unwrap_or_default();
            rows.sort_by(|a,b| a["appId"].as_str().cmp(&b["appId"].as_str()).then_with(|| a["appVersion"].as_u64().cmp(&b["appVersion"].as_u64())));
            Ok(json!(rows.into_iter().map(|row| mark(row,"_parentUnavailable")).collect::<Vec<_>>()))
        },
        ("Title","availableVersions")=>Ok(json!(ctx.state.titledb.versions(parent["titleId"].as_str().unwrap_or_default()).await.map(|v|v.versions.into_iter().map(|version|json!({"version":version,"releaseDate":v.release_dates.get(&version)})).collect::<Vec<_>>()).unwrap_or_default())),
        ("Title","availableDlc")=>Ok(json!(ctx.state.titledb.dlc_for_title(parent["titleId"].as_str().unwrap_or_default()).await.into_iter().map(|v|json!({"appId":v.title_id,"version":v.version})).collect::<Vec<_>>())),
        ("Title","ncaKey")=>Ok(parent["key"].clone()),
        ("TitledbDlc" | "App", "titledb")=>Ok(mark(parent.get("_titledb").cloned().unwrap_or_else(||data.title(&parent["appId"])), "_shallow")),
        ("App","title")=>Ok(mark(parent.get("_title").cloned().unwrap_or_else(||data.title(&parent["titleId"])), "_shallow")),
        ("App","versions")=>{
            if let Some(versions) = parent.get("_versions") { let mut rows = versions.as_array().cloned().unwrap_or_default(); rows.sort_by_key(|v|v["version"].as_u64()); return Ok(json!(rows)); }
            let id=if parent["appType"]=="BASE" {format!("{}800",parent["titleId"].as_str().unwrap_or_default().get(..13).unwrap_or_default())}else{parent["appId"].as_str().unwrap_or_default().into()};
            let mut rows=data.apps.iter().filter(|a|a["appId"]==id).map(|a|json!({"version":a["appVersion"],"owned":a["owned"],"releaseDate":a["releaseDate"],"displayVersion":a["displayVersion"]})).collect::<Vec<_>>();rows.sort_by_key(|v|v["version"].as_u64());Ok(json!(rows))
        }
        ("App","files")=>if data.can_admin {Ok(select(parent.get("_files").and_then(Value::as_array).unwrap_or(&data.files).iter().filter(|f|parent["_fileIds"].as_array().is_some_and(|ids|ids.contains(&f["id"]))).cloned().map(|row| mark(row,"_backlink")).collect::<Vec<_>>(),args,"File",data,false))}else{Ok(Value::Null)},
        ("File","apps")=>Ok(select(parent.get("_apps").and_then(Value::as_array).unwrap_or(&data.apps).iter().filter(|a|a["_fileIds"].as_array().is_some_and(|ids|ids.contains(&parent["id"]))).cloned().map(|row| { let row = mark(row,"_filesUnavailable"); if parent["_backlink"] == true { mark(row,"_shallow") } else { row } }).collect::<Vec<_>>(),args,"App",data,false)),
        ("File","library")=>Ok(data.libraries.iter().find(|l|l["id"].as_str().and_then(|s|s.parse::<i64>().ok())==parent["libraryId"].as_i64()).cloned().unwrap_or(Value::Null)),
        ("Task","children")=>Ok(json!(data.tasks.iter().filter(|t|t["parentId"]==parent["id"]).cloned().map(|row| mark(row,"_shallow")).collect::<Vec<_>>())),
        _=>Ok(parent[field].clone()),
    }
}
fn mark(mut value: Value, flag: &str) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.insert(flag.into(), Value::Bool(true));
    }
    value
}

#[allow(clippy::too_many_lines)] // Dispatch the public mutation contract with shared authorization.
async fn mutate(ctx: &Context, field: &str, args: &Value) -> anyhow::Result<Value> {
    ensure!(ctx.data.can_admin, "Admin access is required for this operation.");
    let storage = ctx.state.storage.as_ref().context("Storage unavailable")?;
    let id = || {
        args["id"].as_str().context("id is required")?.parse::<i64>().map_err(anyhow::Error::from)
    };
    match field {
        "enqueueTask" => {
            crate::tasks::enqueue(
                storage,
                args["name"].as_str().unwrap_or_default(),
                serde_json::from_str(args["input"].as_str().unwrap_or("{}"))?,
            )
            .await
        }
        "cancelTask" => Ok(json!(crate::tasks::cancel(storage, id()?).await?)),
        "dismissTask" => Ok(json!(crate::tasks::dismiss(storage, Some(id()?)).await? > 0)),
        "purgeFailedTasks" => Ok(json!(crate::tasks::dismiss(storage, None).await?)),
        "scanLibrary" => {
            crate::tasks::enqueue(
                storage,
                "scan_library",
                if let Some(path) = args["path"].as_str() {
                    ensure!(
                        ctx.state
                            .settings
                            .read()
                            .await
                            .library
                            .paths
                            .contains(&std::path::PathBuf::from(path)),
                        "Unknown library path"
                    );
                    json!({"library_path":path})
                } else {
                    json!({})
                },
            )
            .await
        }
        "compressFile" | "decompressFile" | "verifyFile" => {
            let file_id = args["fileId"].as_str().context("fileId is required")?.parse::<i64>()?;
            let file_id_text = file_id.to_string();
            let file = ctx
                .data
                .files
                .iter()
                .find(|f| f["id"] == file_id_text)
                .context("File not found")?;
            if field == "compressFile" {
                ensure!(file["compressed"] != true, "File is already compressed");
                ensure!(
                    matches!(file["extension"].as_str(), Some("nsp" | "xci")),
                    "File type cannot be compressed"
                );
            }
            if field == "decompressFile" {
                ensure!(file["compressed"] == true, "File is not compressed");
            }
            let name = match field {
                "compressFile" => "compress_file",
                "decompressFile" => "decompress_file",
                _ => "verify_file",
            };
            crate::tasks::enqueue(storage, name, json!({"file_id":file_id})).await
        }
        "setTitleOverride" | "deleteTitleOverride" => {
            let title_id =
                args["titleId"].as_str().context("titleId is required")?.to_ascii_uppercase();
            ensure!(
                title_id.len() == 16 && title_id.chars().all(|c| c.is_ascii_hexdigit()),
                "Invalid title id"
            );
            if field == "deleteTitleOverride" {
                let delete_id = title_id.clone();
                let removed = storage
                    .with_connection(move |conn| {
                        Ok(conn.execute(
                            "DELETE FROM title_overrides WHERE title_id=?1",
                            [delete_id],
                        )? > 0)
                    })
                    .await?;
                let records = storage.custom_title_records().await?;
                let record =
                    records.iter().find(|(id, _)| id == &title_id).map(|(_, record)| record);
                ctx.state.titledb.set_override(&title_id, record).await?;
                ctx.state
                    .titledb
                    .set_extracted_overrides(storage.extracted_title_records().await?)
                    .await?;
                return Ok(json!(removed));
            }
            let record: Value =
                serde_json::from_str(args["record"].as_str().context("record is required")?)?;
            ensure!(record.is_object(), "record must be a JSON object");
            let save_id = title_id.clone();
            let save_record = record.to_string();
            storage.with_connection(move |conn| {conn.execute("INSERT INTO title_overrides(title_id,record) VALUES(?1,?2) ON CONFLICT(title_id) DO UPDATE SET record=excluded.record",rusqlite::params![save_id,save_record])?;Ok(())}).await?;
            let records = storage.custom_title_records().await?;
            let record = records.iter().find(|(id, _)| id == &title_id).map(|(_, record)| record);
            ctx.state.titledb.set_override(&title_id, record).await?;
            ctx.state
                .titledb
                .set_extracted_overrides(storage.extracted_title_records().await?)
                .await?;
            crate::tasks::enqueue(storage, "process_library", json!({})).await?;
            let refreshed =
                GraphData::load_titles(&ctx.state, true, vec![title_id.clone()]).await?;
            Ok(refreshed.title(&json!(title_id)))
        }
        _ => bail!("Unknown mutation"),
    }
}

pub async fn post(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Result<Response, ApiError> {
    dispatch(state, jar, headers, request, false).await
}
const GRAPHIQL_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>GraphiQL</title>
  <link rel="stylesheet" href="https://unpkg.com/graphiql/graphiql.min.css" />
</head>
<body style="margin:0;height:100vh">
  <div id="graphiql" style="height:100vh"></div>
  <script crossorigin src="https://unpkg.com/react/umd/react.production.min.js"></script>
  <script crossorigin src="https://unpkg.com/react-dom/umd/react-dom.production.min.js"></script>
  <script crossorigin src="https://unpkg.com/graphiql/graphiql.min.js"></script>
  <script>
    const fetcher = GraphiQL.createFetcher({ url: '/api/graphql' });
    ReactDOM.createRoot(document.getElementById('graphiql')).render(
      React.createElement(GraphiQL, { fetcher })
    );
  </script>
</body>
</html>"#;

pub async fn get(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let Some(query) = params.get("query") else {
        graph_access(&state, &headers, &jar).await?;
        return Ok(axum::response::Html(GRAPHIQL_HTML).into_response());
    };
    let mut request = Request::new(query);
    if let Some(name) = params.get("operationName") {
        request = request.operation_name(name);
    }
    if let Some(raw) = params.get("variables") {
        request = request.variables(async_graphql::Variables::from_json(
            serde_json::from_str(raw).map_err(|_| ApiError::InvalidPath)?,
        ));
    }
    dispatch(state, jar, headers, request, true).await
}
async fn dispatch(
    state: AppState,
    jar: CookieJar,
    headers: HeaderMap,
    mut request: Request,
    is_get: bool,
) -> Result<Response, ApiError> {
    let (can_admin, can_shop) = graph_access(&state, &headers, &jar).await?;
    let selected_op = request.operation_name.clone();
    let mutation = request.parsed_query().is_ok_and(|doc| {
        doc.operations.iter().any(|(name, op)| {
            selected_op
                .as_deref()
                .is_none_or(|selected| name.is_some_and(|name| name.as_str() == selected))
                && op.node.ty == async_graphql_parser::types::OperationType::Mutation
        })
    });
    if mutation && is_get {
        return Ok(
            (StatusCode::METHOD_NOT_ALLOWED, "Mutations must be sent by POST").into_response()
        );
    }
    if mutation {
        super::handlers::ensure_same_origin(&headers)?;
    }
    // Direct detail roots can hydrate only the requested games. Other root
    // shapes retain the complete catalogue for filtering and statistics.
    let title_ids = direct_title_ids(&mut request);
    let lightweight_roots = lightweight_query_roots(&mut request);
    let apps_only = request.parsed_query().is_ok_and(|doc| {
        doc.operations.iter().all(|(_, op)| {
            op.node.ty == async_graphql_parser::types::OperationType::Query
                && !op.node.selection_set.node.items.is_empty()
                && op.node.selection_set.node.items.iter().all(|selection| {
                    matches!(&selection.node, async_graphql_parser::types::Selection::Field(field)
                        if matches!(field.node.name.node.as_str(), "apps" | "app"))
                })
        })
    });
    let titles_only = !request.query.contains("apps")
        && request.parsed_query().is_ok_and(|doc| {
            doc.operations.iter().all(|(_, op)| {
                op.node.ty == async_graphql_parser::types::OperationType::Query
                && !op.node.selection_set.node.items.is_empty()
                && op.node.selection_set.node.items.iter().all(|selection| {
                    matches!(&selection.node, async_graphql_parser::types::Selection::Field(field)
                            if matches!(field.node.name.node.as_str(), "titles" | "__typename"))
                })
            })
        });
    let want_media = request.query.contains("icon")
        || request.query.contains("banner")
        || request.query.contains("screenshots");
    let sql_apps = apps_only && state.storage.is_some();
    let data = if sql_apps {
        Ok(GraphData::empty(can_admin))
    } else if let Some((stats, tasks, workers, libraries)) =
        lightweight_roots.filter(|_| state.storage.is_some())
    {
        GraphData::load_admin_or_stats(
            &state,
            can_admin,
            super::graph_data::AdminStatsScope { stats, tasks, workers, libraries },
        )
        .await
    } else if let Some(ids) = title_ids.filter(|_| state.storage.is_some()) {
        GraphData::load_titles(&state, can_admin, ids).await
    } else if titles_only && state.storage.is_some() {
        GraphData::load_titles_catalog(&state, can_admin, want_media).await
    } else if apps_only {
        GraphData::load_apps(&state, can_admin).await
    } else {
        GraphData::load_with_media(&state, can_admin, want_media).await
    }
    .map_err(|error| {
        tracing::error!(%error,"GraphQL snapshot failed");
        ApiError::Internal
    })?;
    request = request.data(Context { state, data, can_shop, sql_apps });
    let result = SCHEMA.execute(request).await;
    let encoded = serde_json::to_vec(&result).map_err(|_| ApiError::Internal)?;
    let etag = (!mutation).then(|| format!("\"{}\"", hex::encode(Sha256::digest(&encoded))));
    let unchanged = etag.as_deref().is_some_and(|tag| {
        headers
            .get("if-none-match")
            .and_then(|s| s.to_str().ok())
            .is_some_and(|s| s.split(',').any(|v| v.trim() == tag))
    });
    let mut response = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(axum::http::header::CONTENT_TYPE, "application/json")], encoded).into_response()
    };
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static(if mutation {
            "no-store"
        } else {
            "private, must-revalidate"
        }),
    );
    response.headers_mut().insert(
        axum::http::header::VARY,
        axum::http::HeaderValue::from_static("Authorization, Cookie"),
    );
    if let Some(tag) = etag {
        response
            .headers_mut()
            .insert(axum::http::header::ETAG, tag.parse().map_err(|_| ApiError::Internal)?);
    }
    Ok(response)
}

fn direct_title_ids(request: &mut Request) -> Option<Vec<String>> {
    let variables = request.variables.clone();
    let selected = request.operation_name.clone();
    let document = request.parsed_query().ok()?;
    let mut ids = Vec::new();
    for (name, operation) in document.operations.iter() {
        if selected
            .as_deref()
            .is_some_and(|selected| name.is_none_or(|name| name.as_str() != selected))
        {
            continue;
        }
        if operation.node.ty != async_graphql_parser::types::OperationType::Query {
            return None;
        }
        for selection in &operation.node.selection_set.node.items {
            let async_graphql_parser::types::Selection::Field(field) = &selection.node else {
                return None;
            };
            if field.node.name.node.as_str() != "title" {
                return None;
            }
            let (_, argument) =
                field.node.arguments.iter().find(|(name, _)| name.node == "titleId")?;
            let value = argument
                .node
                .clone()
                .into_const_with(|name| variables.get(&name).cloned().ok_or(()))
                .ok()?
                .into_json()
                .ok()?;
            ids.push(value.as_str()?.to_ascii_uppercase());
        }
    }
    (!ids.is_empty()).then_some(ids)
}

fn lightweight_query_roots(request: &mut Request) -> Option<(bool, bool, bool, bool)> {
    let selected = request.operation_name.clone();
    let document = request.parsed_query().ok()?;
    let mut matched = false;
    let mut need_stats = false;
    let mut need_tasks = false;
    let mut need_workers = false;
    let mut need_libraries = false;
    for (name, operation) in document.operations.iter() {
        if selected
            .as_deref()
            .is_some_and(|selected| name.is_none_or(|name| name.as_str() != selected))
        {
            continue;
        }
        if operation.node.ty != async_graphql_parser::types::OperationType::Query {
            return None;
        }
        for selection in &operation.node.selection_set.node.items {
            let async_graphql_parser::types::Selection::Field(field) = &selection.node else {
                return None;
            };
            match field.node.name.node.as_str() {
                "stats" => need_stats = true,
                "tasks" | "task" => need_tasks = true,
                "workers" => need_workers = true,
                "libraries" => need_libraries = true,
                "__typename" | "__schema" | "__type" => {}
                _ => return None,
            }
            matched = true;
        }
    }
    matched.then_some((need_stats, need_tasks, need_workers, need_libraries))
}

async fn graph_access(
    state: &AppState,
    headers: &HeaderMap,
    jar: &CookieJar,
) -> Result<(bool, bool), ApiError> {
    let public = state.settings.read().await.shop.public;
    let username = if let Some(username) =
        super::handlers::session_token(jar).and_then(|token| state.sessions.get(token))
    {
        Some(username)
    } else if let Some((name, password)) = extract_basic_auth(headers) {
        state.auth.is_authorized_async(&name, &password).await.then_some(name)
    } else {
        None
    };
    let Some(username) = username else {
        return if public { Ok((false, true)) } else { Err(ApiError::Unauthorized) };
    };
    let roles = state.auth.roles(&username).ok_or(ApiError::Unauthorized)?;
    if !roles.admin_access && !roles.shop_access && !public {
        return Err(ApiError::Forbidden);
    }
    Ok((roles.admin_access, roles.shop_access || public))
}
