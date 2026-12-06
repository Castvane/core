use axum::{
    Json,
    http::header,
    response::{Html, IntoResponse, Redirect},
};
use serde_json::{Value, json};

pub async fn redirect() -> Redirect {
    Redirect::temporary("/api/swagger/index.html")
}

pub async fn index() -> Html<&'static str> {
    Html(
        r#"<!doctype html><html lang="en"><meta charset="utf-8"><title>Castvane Core API</title>
<h1>Castvane Core API</h1><p><a href="doc.json">OpenAPI document</a> · <a href="openapi.json">Download JSON</a></p></html>"#,
    )
}

pub async fn download() -> impl IntoResponse {
    (
        [(
            header::CONTENT_DISPOSITION,
            "attachment; filename=castvane-openapi.json",
        )],
        document().await,
    )
}

pub async fn document() -> Json<Value> {
    let mut spec = json!({
        "openapi": "3.1.0",
        "info": {"title":"Castvane Core", "version":env!("CARGO_PKG_VERSION")},
        "paths": {
            "/ping":{"get":{"summary":"Check liveness","responses":{"200":{"description":"Alive","content":{"text/plain":{"schema":{"const":"pong"}}}}}}},
            "/api":{"get":{"summary":"Discover node and available features","security":[{},{"bearer":[]}],"responses":{"200":{"description":"Discovery document","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Discovery"}}}},"401":error(),"403":error()}}},
            "/api/login":{"post":{
                "summary":"Sign in or exchange an Auth0 access token",
                "description":"Local sign-in requires username and password. When Auth0 is enabled, a mapped provider access token is exchanged for Core tokens using the Authorization header.",
                "security":[{},{"auth0Bearer":[]}],
                "requestBody":{"content":{"application/json":{"schema":{
                    "type":"object","properties":{"username":{"type":"string"},"password":{"type":"string","writeOnly":true}}
                }}}},
                "responses":{"200":tokens(true),"403":error(),"429":error(),"503":error()}
            }},
            "/api/login/refresh":{"get":{"summary":"Issue an access token using a refresh token","security":[{"bearer":[]}],"responses":{"200":tokens(false),"401":error(),"403":error()}}},
            "/api/v3/config":{
                "get":{"summary":"Read effective configuration","security":[{"bearer":[]}],"responses":{"200":{"description":"Configuration and timestamps","content":{"application/json":{"schema":{"type":"object","required":["config","created_at","updated_at","loaded_at","overrides"]}}}},"401":error(),"403":error()}},
                "put":{"summary":"Update a partial configuration","security":[{"bearer":[]}],"requestBody":{"required":true,"content":{"application/json":{"schema":{"type":"object","required":["version"],"properties":{"version":{"enum":[1,2,3]}}}}}},"responses":{"200":ok(),"400":error(),"401":error(),"403":error(),"404":error(),"413":error(),"409":{"description":"Configuration errors keyed by field","content":{"application/json":{"schema":{"type":"object","additionalProperties":{"type":"array","items":{"type":"string"}}}}}}}}
            },
            "/api/v3/config/reload":{"get":{"summary":"Reload configuration","security":[{"bearer":[]}],"responses":{"200":ok(),"401":error(),"403":error(),"404":error()}}}
        },
        "components":{
             "securitySchemes":{
                "bearer":{"type":"http","scheme":"bearer","bearerFormat":"JWT"},
                "auth0Bearer":{"type":"http","scheme":"bearer","bearerFormat":"JWT","description":"An Auth0 access token for exchange at POST /api/login."}
            },
            "schemas":{"OK":{"const":"OK"},"Error":{"type":"object","required":["code","message","details"],"properties":{"code":{"type":"integer"},"message":{"type":"string"},"details":{"type":"array","items":{"type":"string"}}}}}
        }
    });
    discovery_schemas(&mut spec);
    process_paths(&mut spec);
    media_paths(&mut spec);
    operations_paths(&mut spec);
    cluster_paths(&mut spec);
    documentation_paths(&mut spec);
    Json(spec)
}

fn discovery_schemas(spec: &mut Value) {
    let schemas = &mut spec["components"]["schemas"];
    schemas["Discovery"] = json!({
        "type":"object",
        "required":["app","auths","version","capabilities"],
        "properties":{
            "app":{"const":"datarhei-core"},
            "auths":{"type":"array","items":{"type":"string"}},
            "version":{"type":"object","required":["number"],"properties":{
                "number":{"type":"string"},
                "repository_commit":{"type":"string"},"repository_branch":{"type":"string"},
                "build_date":{"type":"string"},"compiler":{"type":"string"},"arch":{"type":"string"}
            }},
            "id":{"type":"string"},"name":{"type":"string"},
            "created_at":{"type":"string","format":"date-time"},
            "uptime_seconds":{"type":"integer","minimum":0},"resources":{"type":"object"},
            "capabilities":{"$ref":"#/components/schemas/DiscoveryCapabilities"}
        }
    });
    let mut capabilities = json!({
        "type":"object",
        "description":"Node feature availability. Management requests still require the relevant authorization. Check /readyz for runtime readiness.",
        "properties":{
            "schema_version":{"const":1},"product":{"const":"castvane"},
            "api_version":{"const":3},"api_prefix":{"const":crate::LEGACY_API_PREFIX},
            "configuration":{"type":"boolean"},"configuration_write":{"type":"boolean"},
            "process_engine":{"type":"boolean"},"local_login":{"type":"boolean"},
            "media":{"type":"boolean"},"clustering":{"type":"boolean"},
            "graphql":{"type":"boolean"},"playout":{"type":"boolean"},
            "transports":{"$ref":"#/components/schemas/DiscoveryTransports"}
        }
    });
    let mut transports = json!({
        "type":"object","properties":{
            "rtmp":{"type":"boolean"},"rtmps":{"type":"boolean"},
            "srt":{"type":"boolean"},"http_flv":{"type":"boolean"}
        }
    });
    for schema in [&mut capabilities, &mut transports] {
        schema["required"] = json!(
            schema["properties"]
                .as_object()
                .into_iter()
                .flat_map(|p| p.keys())
                .collect::<Vec<_>>()
        );
    }
    schemas["DiscoveryCapabilities"] = capabilities;
    schemas["DiscoveryTransports"] = transports;
}

fn documentation_paths(spec: &mut Value) {
    let paths = &mut spec["paths"];
    for (path, description, media_type) in [
        ("/api/swagger/index.html", "OpenAPI index", "text/html"),
        (
            "/api/swagger/doc.json",
            "OpenAPI document",
            "application/json",
        ),
        (
            "/api/swagger/openapi.json",
            "Download the OpenAPI document",
            "application/json",
        ),
        ("/api/graph", "GraphQL index", "text/html"),
        (
            "/api/graph/schema.graphql",
            "Download the GraphQL schema",
            "text/plain",
        ),
    ] {
        paths[path]["get"] = json!({"summary":description, "security":[{"bearer":[]}],
            "responses":{"200":{"description":description, "content":{(media_type): {}}},
                "401":error(),"403":error()}});
    }
    paths["/api/graph/query"]["post"] = json!({
        "summary":"Execute a bounded GraphQL query",
        "description":"Requires an access token when API authentication is enabled. Process fields enforce resource policy. Probe also requires process write permission and an editable process.",
        "security":[{"bearer":[]}],
        "requestBody":{"required":true,"content":{"application/json":{
            "schema":{"type":"object","required":["query"],"properties":{
                "query":{"type":"string"},"variables":{"type":["object","null"]},
                "operationName":{"type":["string","null"]}
            }},"example":{"query":"{ ping }"}
        }}},
        "responses":{"200":{"description":"Execution result, including any GraphQL validation or field errors",
            "content":{"application/json":{"schema":{"type":"object","properties":{
                "data":{"type":["object","null"]},"errors":{"type":"array","items":{"type":"object","required":["message"],"properties":{"message":{"type":"string"},"path":{"type":"array","items":{"type":["integer","string"]}}}}}
            }}}}},
            "400":{"description":"Invalid JSON request"},"401":error(),"403":error(),
            "408":{"description":"Execution deadline exceeded"},"413":{"description":"Request exceeds 128 KiB"}}
    });
}

fn process_paths(spec: &mut Value) {
    let report_search = &[
        "id",
        "reference",
        "idpattern",
        "refpattern",
        "ownerpattern",
        "domainpattern",
        "zonepattern",
        "state",
        "from",
        "to",
        "offset",
        "limit",
    ][..];
    let list_filters = &[
        "id",
        "reference",
        "idpattern",
        "refpattern",
        "ownerpattern",
        "domainpattern",
        "zonepattern",
        "filter",
        "offset",
        "limit",
    ][..];
    for (path, method, query, request, response) in [
        ("/skills", "get", &[][..], "", "Skills"),
        ("/skills/reload", "get", &[][..], "", "Skills"),
        ("/process", "get", list_filters, "", "Processes"),
        (
            "/process",
            "post",
            &[][..],
            "ProcessConfiguration",
            "ProcessConfiguration",
        ),
        (
            "/process/{id}",
            "get",
            &["domain", "filter"][..],
            "",
            "Process",
        ),
        (
            "/process/{id}",
            "put",
            &["domain", "force"][..],
            "ProcessConfiguration",
            "ProcessConfiguration",
        ),
        (
            "/process/{id}",
            "delete",
            &["domain", "purge"][..],
            "",
            "OK",
        ),
        (
            "/process/{id}/config",
            "get",
            &["domain"][..],
            "",
            "ProcessConfiguration",
        ),
        (
            "/process/{id}/state",
            "get",
            &["domain"][..],
            "",
            "ProcessState",
        ),
        (
            "/process/{id}/report",
            "get",
            &["domain", "created_at", "exited_at"][..],
            "",
            "ProcessReport",
        ),
        (
            "/process/{id}/report",
            "put",
            &["domain"][..],
            "ReportImport",
            "OK",
        ),
        (
            "/process/{id}/command",
            "put",
            &["domain"][..],
            "ProcessCommand",
            "OK",
        ),
        (
            "/process/probe",
            "post",
            &[][..],
            "ProcessConfiguration",
            "Probe",
        ),
        (
            "/process/validate",
            "post",
            &[][..],
            "ProcessConfiguration",
            "ProcessConfiguration",
        ),
        ("/process/{id}/probe", "get", &["domain"][..], "", "Probe"),
        (
            "/process/{id}/metadata",
            "get",
            &["domain"][..],
            "",
            "Metadata",
        ),
        (
            "/process/{id}/metadata/{key}",
            "get",
            &["domain"][..],
            "",
            "Document",
        ),
        (
            "/process/{id}/metadata/{key}",
            "put",
            &["domain"][..],
            "Document",
            "Document",
        ),
        ("/metadata", "get", &[][..], "", "Metadata"),
        ("/metadata/{key}", "get", &[][..], "", "Document"),
        ("/metadata/{key}", "put", &[][..], "Document", "Document"),
        ("/report/process", "get", report_search, "", "ReportSearch"),
    ] {
        let parameters: Vec<_> = ["id", "key"]
            .into_iter()
            .filter(|name| path.contains(&format!("{{{name}}}")))
            .map(|name| json!({"name":name,"in":"path","required":true,"schema":{"type":"string"}}))
            .chain(query.iter().map(|name| {
                let schema = match *name {
                    "offset" | "limit" => json!({"type":"integer","minimum":0}),
                    "created_at" | "exited_at" | "from" | "to" => {
                        json!({"type":"integer","format":"int64"})
                    }
                    "force" => json!({"type":"string","enum":["restart"]}),
                    "purge" => json!({"type":"boolean","default":true}),
                    _ => json!({"type":"string"}),
                };
                json!({"name":name,"in":"query","schema":schema})
            }))
            .collect();
        let mut operation = json!({
            "tags":["Process engine"], "security":[{"bearer":[]}], "parameters":parameters,
            "responses":{"200":if response == "OK" { ok() } else { json!({
                "description":"Legacy v3 response", "content":schema_content(response)
            }) },"400":error(),"401":error(),"403":error(),"404":error(),"409":error(),"503":error()}
        });
        if !request.is_empty() {
            operation["requestBody"] = json!({"required":true,"content":schema_content(request)});
            operation["responses"]["413"] = error();
        }
        if path == "/process" && method == "get" {
            operation["responses"]["413"] = error();
        }
        spec["paths"][format!("/api/v3{path}")][method] = operation;
    }
    let schemas = &mut spec["components"]["schemas"];
    schemas["Document"] = json!({});
    schemas["Metadata"] = json!({"type":["object","null"]});
    schemas["ProcessEndpoint"] = json!({"type":"object","properties":{
        "id":{"type":"string"},"address":{"type":"string"},
        "options":{"type":["array","null"],"items":{"type":"string"}},
        "cleanup":{"type":["array","null"],"items":{"type":"object"}}
    }});
    schemas["ProcessConfiguration"] = json!({"type":"object","properties":{
        "id":{"type":"string"},"owner":{"type":"string"},"domain":{"type":"string"},"zone":{"type":"string"},
        "binary":{"type":"string"},"type":{"const":"ffmpeg"},"reference":{"type":"string"},
        "input":{"type":["array","null"],"items":{"$ref":"#/components/schemas/ProcessEndpoint"}},
        "output":{"type":["array","null"],"items":{"$ref":"#/components/schemas/ProcessEndpoint"}},
        "options":{"type":["array","null"],"items":{"type":"string"}},
        "reconnect":{"type":"boolean"},"autostart":{"type":"boolean"},
        "reconnect_delay_seconds":{"type":"integer","minimum":0},"reconnect_max_retries":{"type":"integer","minimum":0},
        "stale_timeout_seconds":{"type":"integer","minimum":0},"runtime_duration_seconds":{"type":"integer","minimum":0},
        "scheduler":{"type":"string","description":"Cron expression or RFC3339 timestamp"},
        "limits":{"type":"object"},"metadata":{"type":"object"},
        "log_patterns":{"type":["array","null"],"items":{"type":"string"}}
    }});
    schemas["ProcessCommand"] = json!({"type":"object","required":["command"],"properties":{
        "command":{"enum":["start","stop","reload","restart"]},"reason":{"type":["string","null"]}
    }});
    schemas["ProcessState"] = json!({"type":"object","required":["order","exec","progress","resources"],"properties":{
        "order":{"enum":["start","stop"]},"exec":{"enum":["finished","starting","running","finishing","failed","killed"]},
        "progress":{"$ref":"#/components/schemas/ProcessProgress"},"resources":{"type":"object"},"pid":{"type":"integer"},
        "limit_mode":{"enum":["hard","soft","none"]}
    }});
    schemas["ProcessProgress"] = json!({"type":"object","properties":{
        "started":{"type":"boolean"},"frame":{"type":"integer"},"packet":{"type":"integer"},
        "fps":{"type":"number"},"q":{"type":"number"},"size_kb":{"type":"integer"},
        "time":{"type":"number","description":"Output timestamp in seconds"},
        "bitrate_kbit":{"type":"number"},"speed":{"type":"number"},
        "drop":{"type":"integer"},"dup":{"type":"integer"},
        "inputs":{"type":"array","items":{"$ref":"#/components/schemas/ProcessStreamProgress"}},
        "outputs":{"type":"array","items":{"$ref":"#/components/schemas/ProcessStreamProgress"}},
        "mapping":{"$ref":"#/components/schemas/ProcessStreamMapping"}
    }});
    schemas["ProcessStreamMapping"] = json!({"type":"object","required":["graphs","mapping"],
        "description":"Filter links and stream routes reported by compatible FFmpeg builds. Both arrays are empty when the build emits no mapping.",
        "properties":{
            "graphs":{"type":"array","maxItems":64,"items":{"type":"object","properties":{
                "index":{"type":"integer"},"id":{"type":"string"},"name":{"type":"string"},
                "filter":{"type":"string"},"dst_id":{"type":"string"},"dst_name":{"type":"string"},
                "dst_filter":{"type":"string"},"inpad":{"type":"string"},"outpad":{"type":"string"},
                "timebase":{"type":"string"},"type":{"type":"string"},"format":{"type":"string"},
                "sampling":{"type":"integer"},"layout":{"type":"string"},"width":{"type":"integer"},"height":{"type":"integer"}
            }}},
            "mapping":{"type":"array","maxItems":64,"items":{"type":"object","properties":{
                "input":{"type":"integer","minimum":-1},"output":{"type":"integer","minimum":-1},
                "index":{"type":"integer","minimum":-1},"id":{"type":"string"},"name":{"type":"string"},"copy":{"type":"boolean"}
            }}}
        }
    });
    schemas["ProcessStreamProgress"] = json!({"type":"object","properties":{
        "id":{"type":"string"},"address":{"type":"string"},"index":{"type":"integer"},"stream":{"type":"integer"},
        "frame":{"type":"integer"},"keyframe":{"type":"integer"},"packet":{"type":"integer"},
        "size_kb":{"type":"integer"},"extradata_size_bytes":{"type":"integer"},
        "avstream":{"anyOf":[{"$ref":"#/components/schemas/AVStreamDiagnostics"},{"type":"null"}],
            "description":"Input diagnostics when FFmpeg emits a matching AVstream record."},
        "tee":{"type":"array","maxItems":16,"description":"Last destination status reported by FFmpeg during this run.",
            "items":{"type":"object","properties":{
                "id":{"type":"string"},"address":{"const":"[redacted]"},"format":{"type":"string"},
                "fifo_enabled":{"type":"boolean"},"state":{"enum":["","running","failed"]},
                "fifo_state":{"enum":["","running","restarting","failed"]},
                "fifo_recovery_attempts_total":{"type":"integer","minimum":0}
            }}},
        "fps":{"type":"number"},"framerate":{"type":"object","properties":{
            "min":{"type":"number"},"max":{"type":"number"},"avg":{"type":"number"}
        }}
    }});
    schemas["AVStreamDiagnostics"] = json!({"type":"object","properties":{
        "input":{"$ref":"#/components/schemas/AVStreamIO"},"output":{"$ref":"#/components/schemas/AVStreamIO"},
        "queue":{"type":"integer","minimum":0},"aqueue":{"type":"integer","minimum":0},
        "dup":{"type":"integer","minimum":0},"drop":{"type":"integer","minimum":0},"enc":{"type":"integer","minimum":0},
        "looping":{"type":"boolean"},"looping_runtime":{"type":"integer","minimum":0},
        "duplicating":{"type":"boolean"},"gop":{"type":"string"},"mode":{"type":"string"},
        "codec":{"type":"string"},"profile":{"type":"integer"},"level":{"type":"integer"},
        "pix_fmt":{"type":"string"},"width":{"type":"integer","minimum":0},"height":{"type":"integer","minimum":0},
        "sample_fmt":{"type":"string"},"sampling_hz":{"type":"integer","minimum":0},
        "layout":{"type":"string"},"channels":{"type":"integer","minimum":0}
    }});
    schemas["AVStreamIO"] = json!({"type":"object","properties":{
        "state":{"enum":["","idle","running"]},"packet":{"type":"integer","minimum":0},
        "time":{"type":"integer","minimum":0},"size_kb":{"type":"integer","minimum":0}
    }});
    schemas["ProcessReport"] = json!({"type":"object","required":["history"],"properties":{
        "history":{"type":"array","items":{"type":"object"}}
    }});
    schemas["ReportImport"] = json!({"type":"object","properties":{
        "history":{"type":["array","null"],"items":{"type":"object"},
            "description":"Omission, null, and an empty array clear stored history."}
    }});
    schemas["Process"] = json!({"type":"object","required":["id","type"],"properties":{
        "id":{"type":"string"},"domain":{"type":"string"},"type":{"const":"ffmpeg"},
        "config":{"$ref":"#/components/schemas/ProcessConfiguration"},
        "state":{"$ref":"#/components/schemas/ProcessState"},
        "report":{"$ref":"#/components/schemas/ProcessReport"},
        "metadata":{"type":"object"}
    }});
    schemas["Processes"] = json!({"type":"array","items":{"$ref":"#/components/schemas/Process"}});
    schemas["ReportSearch"] = json!({"type":"array","items":{"type":"object","properties":{
        "id":{"type":"string"},"domain":{"type":"string"},"reference":{"type":"string"},
        "exit_state":{"type":"string"},"created_at":{"type":"integer"},"exited_at":{"type":"integer"}
    }}});
    schemas["Probe"] = json!({"type":"object","properties":{
        "streams":{"type":"array","items":{"type":"object","properties":{
            "profile":{"type":"string","description":"Codec profile name reported by FFprobe, when available"},
            "level":{"type":"integer","description":"Codec level reported by FFprobe, when available"},
            "sample_fmt":{"type":"string","description":"Audio sample format reported by FFprobe, when available"}
        }}},"log":{"type":"array","items":{"type":"string"}}
    }});
    schemas["Skills"] = json!({"type":"object","properties":{
        "ffmpeg":{"type":"object","properties":{"version":{"type":"string"},"configuration":{"type":"string"}}},
        "ffprobe_available":{"type":"boolean"},"ffprobe_version":{"type":["string","null"]},"resource_monitor":{"type":"object"}
    }});
}

fn schema_content(schema: &str) -> Value {
    json!({"application/json":{"schema":{"$ref":format!("#/components/schemas/{schema}")}}})
}

fn media_paths(spec: &mut Value) {
    let listing = &[
        "glob",
        "pattern",
        "size_min",
        "size_max",
        "lastmod_start",
        "lastmod_end",
        "sort",
        "order",
    ][..];
    for (path, methods, query, body) in [
        ("/fs", &["get"][..], &["usage"][..], ""),
        ("/fs", &["put"][..], &[][..], "StorageOperation"),
        ("/fs/{storage}", &["get", "delete"][..], listing, ""),
        (
            "/fs/{storage}/{path}",
            &["get", "head"][..],
            &["filename"][..],
            "",
        ),
        ("/fs/{storage}/{path}", &["delete"][..], &[][..], ""),
        ("/fs/{storage}/{path}", &["put"][..], &[][..], "binary"),
        ("/rtmp", &["get"][..], &[][..], ""),
        ("/rtmp/channels", &["get"][..], &[][..], ""),
        ("/rtmp/disconnect", &["put"][..], &["path"][..], ""),
        ("/srt", &["get"][..], &[][..], ""),
        ("/srt/channels", &["get"][..], &[][..], ""),
        ("/srt/disconnect", &["put"][..], &[][..], ""),
        ("/session", &["get"][..], &["collectors"][..], ""),
        ("/session/active", &["get"][..], &["collectors"][..], ""),
        (
            "/session/token/{username}",
            &["put"][..],
            &["domain"][..],
            "ViewerTokens",
        ),
        ("/alias", &["get"][..], &[][..], ""),
        ("/alias", &["post"][..], &[][..], "Alias"),
        ("/alias", &["put"][..], &[][..], "Aliases"),
        ("/alias/rule", &["get", "delete"][..], &["pattern"][..], ""),
        ("/alias/rule", &["put"][..], &["pattern"][..], "Alias"),
        ("/widget/process/{id}", &["get"][..], &["domain"][..], ""),
        (
            "/process/{id}/playout/{input}/status",
            &["get"][..],
            &["domain"][..],
            "",
        ),
        (
            "/process/{id}/playout/{input}/reopen",
            &["get"][..],
            &["domain"][..],
            "",
        ),
        (
            "/process/{id}/playout/{input}/stream",
            &["put"][..],
            &["domain"][..],
            "",
        ),
        (
            "/process/{id}/playout/{input}/keyframe/{name}",
            &["get"][..],
            &["domain"][..],
            "",
        ),
        (
            "/process/{id}/playout/{input}/errorframe/encode",
            &["get"][..],
            &["domain"][..],
            "",
        ),
        (
            "/process/{id}/playout/{input}/errorframe/{name}",
            &["put", "post"][..],
            &["domain"][..],
            "",
        ),
    ] {
        let parameters = ["storage", "path", "id", "input", "name", "username"]
            .into_iter()
            .filter(|name| path.contains(&format!("{{{name}}}")))
            .map(|name| json!({"name":name,"in":"path","required":true,"schema":{"type":"string"}}))
            .chain(query.iter().map(|name| {
                let schema = match *name {
                    "size_min" | "size_max" => {
                        json!({"type":"integer","format":"int64","default":0,
                        "description":"Values at or below zero leave the bound open."})
                    }
                    "lastmod_start" | "lastmod_end" => json!({"type":"integer","format":"int64",
                        "description":"Inclusive Unix seconds."}),
                    "filename" => json!({"type":"string","maxLength":255,
                        "description":"Attachment name encoded using RFC 8187."}),
                    _ => json!({"type":"string"}),
                };
                json!({"name":name,"in":"query","required":path=="/alias/rule",
                "schema":schema})
            }))
            .collect::<Vec<_>>();
        for method in methods {
            let mut operation = json!({
                "tags":["Media and storage"],
                "security":if path.starts_with("/widget") { json!([]) } else { json!([{"bearer":[]}]) },
                "parameters":parameters,
                "responses":{"200":{"description":"Legacy media response"},"400":error(),
                    "401":error(),"403":error(),"404":error(),"503":error()}
            });
            let response = match (path, *method) {
                ("/fs", "get") => Some("StorageMounts"),
                ("/fs/{storage}", "get") => Some("StorageFiles"),
                ("/fs/{storage}", "delete") => Some("Paths"),
                ("/fs", "put")
                | ("/rtmp/disconnect" | "/srt/disconnect", "put")
                | ("/alias/rule", "delete") => Some("OK"),
                ("/session/token/{username}", "put") => Some("ViewerTokens"),
                ("/widget/process/{id}", "get") => Some("ViewerWidget"),
                ("/alias", "get" | "put") => Some("Aliases"),
                ("/alias", "post") | ("/alias/rule", "get" | "put") => Some("Alias"),
                ("/rtmp", "get") => Some("StreamNames"),
                ("/rtmp/channels" | "/srt/channels", "get") => Some("MediaChannels"),
                ("/srt", "get") => Some("LegacySrtChannels"),
                ("/session", "get") => Some("SessionSummary"),
                ("/session/active", "get") => Some("ActiveSessions"),
                _ => None,
            };
            if let Some(schema) = response {
                operation["responses"]["200"]["content"] = schema_content(schema);
            }
            if path == "/session/token/{username}" {
                operation["description"] = json!(
                    "An administrator may issue viewer tokens for an active account. A managed user needs a session write grant on its own name in the selected domain. Playback rechecks managed filesystem permissions and revocation."
                );
            }
            if path.ends_with("/{path}") {
                if matches!(*method, "get" | "head") {
                    operation["responses"]["200"]["headers"]["Content-Disposition"] = json!({
                        "description":"RFC 8187 attachment name when filename is supplied",
                        "schema":{"type":"string"}
                    });
                    operation["responses"]["206"] = json!({"description":"Partial content"});
                    operation["responses"]["416"] = json!({"description":"Range not satisfiable"});
                    operation["responses"]["304"] = json!({"description":"Not modified"});
                } else if *method == "put" {
                    operation["responses"]["201"] = json!({"description":"Created"});
                    operation["responses"]["204"] = json!({"description":"Replaced"});
                    for code in ["201", "204"] {
                        operation["responses"][code]["headers"]["Content-Location"] = json!({
                            "description":"Published file API path",
                            "schema":{"type":"string"}
                        });
                    }
                    operation["responses"]["507"] = error();
                }
            }
            if path.contains("/playout/") {
                operation["description"] = json!(
                    "Requires the live playout input in Castvane FFmpeg and enablement in Core."
                );
                operation["responses"]["501"] = error();
                if path.ends_with("/status") {
                    operation["responses"]["200"]["content"] = schema_content("PlayoutStatus");
                } else if path.contains("/keyframe/") {
                    operation["responses"]["200"]["content"] = json!({
                        "image/jpeg":{"schema":{"type":"string","format":"binary"}},
                        "image/png":{"schema":{"type":"string","format":"binary"}}
                    });
                } else if path.ends_with("/reopen") {
                    operation["description"] = json!(
                        "Reopen the active input. Requires a writable API and process write permission."
                    );
                    operation["responses"]["200"]["content"] =
                        json!({"text/plain":{"schema":{"const":"OK"}}});
                    operation["responses"]["405"] = error();
                } else if path.ends_with("/stream") {
                    operation["description"] = json!(
                        "Switch to a compatible source without restarting the process. Requires a writable API and process write permission. Delegated users also require a configured FFmpeg input allowlist."
                    );
                    operation["requestBody"] = json!({"required":true,"content":{"text/plain":{
                        "schema":{"type":"string","maxLength":2048},"example":"https://media.example.net/live/index.m3u8"
                    }}});
                    if let Some(responses) = operation["responses"].as_object_mut() {
                        responses.remove("200");
                    }
                    operation["responses"]["204"] =
                        json!({"description":"Source switch acknowledged"});
                    for code in ["405", "409", "413"] {
                        operation["responses"][code] = error();
                    }
                } else {
                    operation["description"] =
                        json!("Image-based error-frame encoding is unavailable.");
                    if let Some(responses) = operation["responses"].as_object_mut() {
                        responses.remove("200");
                    }
                }
            }
            if !body.is_empty() {
                let content = if body == "binary" {
                    json!({"application/octet-stream":{"schema":{"type":"string","format":"binary"}}})
                } else {
                    json!({"application/json":{"schema":{"$ref":format!("#/components/schemas/{body}")}}})
                };
                operation["requestBody"] = json!({"required":true,"content":content});
            }
            if path.contains("/playout/") {
                let mut cluster_operation = operation.clone();
                cluster_operation["tags"] = json!(["Cluster"]);
                let description = operation["description"].as_str().unwrap_or_default();
                cluster_operation["description"] = json!(format!(
                    "{description} Send to the cluster leader. The assigned worker executes the operation using its current ownership lease."
                ));
                cluster_operation["responses"]["409"] = error();
                spec["paths"][format!("/api/v3/cluster{path}")][*method] = cluster_operation;
            }
            spec["paths"][format!("/api/v3{path}")][*method] = operation;
        }
    }
    let schemas = &mut spec["components"]["schemas"];
    schemas["PlayoutStatus"] = json!({"type":"object","required":["id","url","input","output","swap"],
        "properties":{"id":{"type":"string"},"url":{"type":"string"},"stream":{"type":"integer"},
            "queue":{"type":"integer"},"aqueue":{"type":"integer"},"dup":{"type":"integer"},
            "drop":{"type":"integer"},"enc":{"type":"integer"},"looping":{"type":"boolean"},
            "duplicating":{"type":"boolean"},"gop":{"type":"string"},"debug":{"type":"object"},
            "input":{"$ref":"#/components/schemas/PlayoutCounters"},
            "output":{"$ref":"#/components/schemas/PlayoutCounters"},
            "swap":{"type":"object","properties":{"url":{"type":"string"},"status":{"type":"string"},
                "lasturl":{"type":"string"},"lasterror":{"type":"string"}}}}});
    schemas["PlayoutCounters"] = json!({"type":"object","required":["state","packet","time","size_kb"],
        "properties":{"state":{"enum":["running","idle"]},"packet":{"type":"integer"},
            "time":{"type":"integer"},"size_kb":{"type":"integer"}}});
    schemas["Paths"] = json!({"type":"array","items":{"type":"string"}});
    schemas["StorageMounts"] = json!({"type":"array","items":{"type":"object","required":["name","type","mount"],
        "properties":{"name":{"type":"string"},"type":{"type":"string"},"mount":{"type":"string"},
            "usage":{"type":"object"},"capabilities":{"type":"object","additionalProperties":{"type":"boolean"}}}}});
    schemas["StorageFiles"] = json!({"type":"array","items":{"type":"object",
        "required":["name","size_bytes","last_modified"],"properties":{"name":{"type":"string"},
            "size_bytes":{"type":"integer","minimum":0},"last_modified":{"type":"integer","minimum":0}}}});
    schemas["ViewerWidget"] = json!({"type":"object","required":["current_sessions","total_sessions","uptime"],
        "properties":{"current_sessions":{"type":"integer"},"total_sessions":{"type":"integer"},"uptime":{"type":"integer"}}});
    schemas["StreamNames"] = json!({"type":"array","items":{"type":"object","required":["name"],
        "properties":{"name":{"type":"string"}}}});
    schemas["MediaChannels"] = json!({"type":"array","items":{"type":"object",
        "required":["name","is_proxy","publisher","subscriber"],"properties":{"name":{"type":"string"},
            "is_proxy":{"type":"boolean"},"publisher":{"type":"object"},
            "subscriber":{"type":["array","null"],"items":{"type":"object"}}}}});
    schemas["LegacySrtChannels"] = json!({"type":"array","items":{"type":"object",
        "required":["name","socketid","subscriber","connections","log"],
        "properties":{"name":{"type":"string"},"socketid":{"type":"integer"},
            "subscriber":{"type":"array","items":{"type":"integer"}},"connections":{"type":"object"},
            "log":{"type":"object"}}}});
    schemas["SessionSummary"] = json!({"type":"object","additionalProperties":{
        "type":"object","required":["active","summary"],"properties":{
            "active":{"type":"object","required":["list","sessions","bandwidth_rx_mbit","bandwidth_tx_mbit","max_sessions","max_bandwidth_rx_mbit","max_bandwidth_tx_mbit"],"properties":{
                "list":{"type":"array","items":{"$ref":"#/components/schemas/ActiveSession"}},
                "sessions":{"type":"integer"},"max_sessions":{"type":"integer"},
                "bandwidth_rx_mbit":{"type":"number"},"bandwidth_tx_mbit":{"type":"number"},
                "max_bandwidth_rx_mbit":{"type":"number"},"max_bandwidth_tx_mbit":{"type":"number"}
            }},
            "summary":{"type":"object","required":["sessions","traffic_rx_mb","traffic_tx_mb","reference","remote","local"],"properties":{
                "sessions":{"type":"integer"},"traffic_rx_mb":{"type":"integer"},"traffic_tx_mb":{"type":"integer"},
                "reference":{"type":"object","additionalProperties":{"type":"object"}},
                "remote":{"type":"object"},"local":{"type":"object"}
            }}
        }
    }});
    schemas["ActiveSessions"] = json!({"type":"object","additionalProperties":{"type":"array","items":{"$ref":"#/components/schemas/ActiveSession"}}});
    schemas["ActiveSession"] = json!({"type":"object","required":["id","reference","created_at","local","remote","extra","bytes_rx","bytes_tx","bandwidth_rx_kbit","bandwidth_tx_kbit"],"properties":{
        "id":{"type":"string"},"reference":{"type":"string"},"created_at":{"type":"integer"},
        "local":{"type":"string"},"remote":{"type":"string"},"extra":{"type":"object"},
        "bytes_rx":{"type":"integer"},"bytes_tx":{"type":"integer"},
        "bandwidth_rx_kbit":{"type":"number"},"bandwidth_tx_kbit":{"type":"number"},"hls":{"type":"object"}
    }});

    schemas["Alias"] = json!({"type":"object","required":["pattern","target"],
        "properties":{"pattern":{"type":"string"},"target":{"type":"string"}}});
    schemas["Aliases"] = json!({"type":"array","items":{"$ref":"#/components/schemas/Alias"}});
    schemas["ViewerTokens"] = json!({"type":"array","items":{"type":"object",
        "properties":{"match":{"type":"string"},"remote":{"type":["array","null"],"items":{"type":"string"}},"ttl_sec":{"type":"integer","minimum":1,"maximum":604800},"extra":{},
                      "token":{"type":"string","readOnly":true}}}});
    schemas["StorageOperation"] = json!({"type":"object","required":["source","target","operation"],
        "properties":{"operation":{"enum":["copy","move"]},"source":{"type":"string"},
                      "target":{"type":"string"},"bandwidth_limit_kbit":{"type":"integer","minimum":0}}});
}

fn operations_paths(spec: &mut Value) {
    for (path, methods) in [
        ("/healthz", &["get"][..]),
        ("/readyz", &["get"][..]),
        ("/metrics", &["get"][..]),
        ("/api/v3/iam/me", &["get"][..]),
        ("/api/v3/iam/user", &["get", "post"][..]),
        ("/api/v3/iam/user/{name}", &["get", "put", "delete"][..]),
        ("/api/v3/iam/user/{name}/policy", &["put"][..]),
        ("/api/v3/iam/user/{name}/revoke", &["put"][..]),
        ("/api/v3/iam/signing-key/rotate", &["put"][..]),
        ("/api/v3/zone", &["get", "post"][..]),
        ("/api/v3/zone/{id}", &["get", "put", "delete"][..]),
        ("/api/v3/metrics", &["get", "post"][..]),
        ("/api/v3/log", &["get"][..]),
        ("/api/v3/events", &["post"][..]),
        ("/api/v3/events/log", &["post"][..]),
        ("/api/v3/events/process", &["post"][..]),
        ("/api/v3/events/media/{kind}", &["post"][..]),
        ("/api/v3/resources", &["get"][..]),
        ("/api/v3/audit", &["get"][..]),
    ] {
        let query = match path {
            "/api/v3/iam/user" | "/api/v3/iam/user/{name}" | "/api/v3/iam/user/{name}/policy" => {
                &["domain"][..]
            }
            "/api/v3/log" => &["format", "component", "apidomain"][..],
            "/api/v3/metrics" => &["apidomain"][..],
            "/api/v3/events/media/{kind}" => &["glob"][..],
            "/api/v3/audit" => &["after"][..],
            _ => &[],
        };
        let parameters: Vec<_> = ["name", "id", "kind"]
            .into_iter()
            .filter(|name| path.contains(&format!("{{{name}}}")))
            .map(|name| json!({"name":name,"in":"path","required":true,"schema":{"type":"string"}}))
            .chain(query.iter().map(|name| {
                json!({"name":name,"in":"query","schema":{"type":
                    if *name == "after" {"integer"} else {"string"}
                }})
            }))
            .collect();
        for method in methods {
            let mut operation = json!({
                "tags":["Operations and IAM"],"parameters":parameters,
                "security":if matches!(path,"/healthz"|"/readyz") {json!([])} else {json!([{"bearer":[]}])},
                "responses":{"200":{"description":"Operation completed"},
                    "400":error(),"401":error(),"403":error(),"404":error(),"409":error(),"503":error()}
            });
            let schema = match (path, *method) {
                ("/api/v3/iam/user", "post") | ("/api/v3/iam/user/{name}", "put") => {
                    Some("IdentityWrite")
                }
                ("/api/v3/iam/user/{name}/policy", "put") => Some("IdentityPolicies"),
                ("/api/v3/zone", "post") | ("/api/v3/zone/{id}", "put") => Some("ZoneWrite"),
                ("/api/v3/metrics", "post") => Some("MetricsQuery"),
                ("/api/v3/events" | "/api/v3/events/log", "post") => Some("LogEventFilters"),
                ("/api/v3/events/process", "post") => Some("ProcessEventFilters"),
                _ => None,
            };
            if let Some(schema) = schema {
                operation["requestBody"] = json!({"required":!path.starts_with("/api/v3/events"),"content":schema_content(schema)});
            }
            let identity_response = match (path, *method) {
                ("/api/v3/iam/me", "get") => Some("Identity"),
                ("/api/v3/iam/user", "get") => Some("IdentityList"),
                ("/api/v3/iam/user", "post") | ("/api/v3/iam/user/{name}", "get" | "put") => {
                    Some("Identity")
                }
                ("/api/v3/iam/user/{name}/policy", "put") => Some("IdentityPolicies"),
                _ => None,
            };
            if let Some(schema) = identity_response {
                operation["responses"]["200"]["content"] = schema_content(schema);
                operation["description"] = json!(if path.ends_with("/me") {
                    "Returns the authenticated identity and its assigned policies. Credentials are redacted."
                } else if *method == "get" {
                    "Lists or retrieves identities visible to the caller's IAM read policy in the selected domain. Credentials are redacted."
                } else {
                    "Administrators or callers with scoped IAM write permission may change ordinary identities within the caller's delegated grants."
                });
            }
            if matches!(
                (path, *method),
                ("/api/v3/iam/user/{name}", "delete")
                    | (
                        "/api/v3/iam/user/{name}/revoke" | "/api/v3/iam/signing-key/rotate",
                        "put"
                    )
            ) {
                operation["responses"]["200"] = ok();
                operation["description"] = json!(if *method == "delete" {
                    "Delete an ordinary identity within the caller's delegated grants."
                } else {
                    "Requires administrator authorization."
                });
            }
            if path.starts_with("/api/v3/iam/") && *method != "get" {
                operation["responses"]["405"] = error();
            }
            let operations_response = match (path, *method) {
                ("/api/v3/metrics", "get") => Some("MetricDescriptions"),
                ("/api/v3/metrics", "post") => Some("MetricSeries"),
                ("/api/v3/log", "get") => Some("ApplicationLog"),
                _ => None,
            };
            if let Some(schema) = operations_response {
                operation["responses"]["200"]["content"] = schema_content(schema);
            }
            if path.starts_with("/api/v3/events") {
                operation["responses"]["200"]["content"] =
                    json!({"application/x-json-stream":{"schema":{"type":"string"}}});
                if path == "/api/v3/events/media/{kind}" {
                    operation["responses"]["200"]["content"]["application/x-json-stream"]["example"] = json!(
                        "{\"action\":\"list\",\"names\":[\"/live.ts\"],\"files\":[{\"name\":\"/live.ts\",\"ts\":1700000000123}],\"ts\":1700000000456}\n"
                    );
                }
                if matches!(path, "/api/v3/events" | "/api/v3/events/log") {
                    operation["responses"]["200"]["content"]["text/event-stream"] =
                        json!({"schema":{"type":"string"}});
                }
            }
            if path == "/metrics" {
                operation["responses"]["200"]["content"] =
                    json!({"text/plain":{"schema":{"type":"string"}}});
            }
            spec["paths"][path][*method] = operation;
        }
    }
    let schemas = &mut spec["components"]["schemas"];
    for (name, fields) in [
        (
            "LogEventFilters",
            &["event", "message", "level", "caller", "core_id"][..],
        ),
        (
            "ProcessEventFilters",
            &["pid", "domain", "type", "core_id"][..],
        ),
    ] {
        let mut properties = serde_json::Map::new();
        for field in fields {
            properties.insert((*field).to_owned(), json!({"type":"string"}));
        }
        if name == "LogEventFilters" {
            properties.insert(
                "data".into(),
                json!({"type":"object","additionalProperties":{"type":"string"}}),
            );
        }
        schemas[name] = json!({"type":"object","properties":{"filters":{"type":"array","maxItems":32,
            "items":{"type":"object","properties":properties}
        }}});
    }
    schemas["IdentityWrite"] = json!({"type":"object","properties":{
        "name":{"type":"string"},"alias":{"type":"string"},"superuser":{"type":"boolean"},"active":{"type":"boolean"},
        "policies":{"$ref":"#/components/schemas/IdentityPolicies"},
        "auth":{"type":"object","writeOnly":true,"properties":{"api":{"type":"object",
            "properties":{"userpass":{"type":"string","writeOnly":true,"format":"password"}}}}}
    }});
    schemas["Identity"] = json!({"type":"object",
        "required":["name","alias","created_at","updated_at","superuser","active","auth","policies"],
        "properties":{
            "name":{"type":"string"},"alias":{"type":"string"},
            "created_at":{"type":"integer"},"updated_at":{"type":"integer"},
            "superuser":{"type":"boolean"},"active":{"type":"boolean"},
            "policies":{"$ref":"#/components/schemas/IdentityPolicies"},
            "auth":{"type":"object","properties":{
                "api":{"type":"object","properties":{"userpass":{"const":""},
                    "auth0":{"type":"object","properties":{
                        "user":{"const":""},"tenant":{"type":"object","properties":{
                            "domain":{"const":""},"audience":{"const":""},"client_id":{"const":""}
                        }}
                    }}
                }},
                "services":{"type":"object","properties":{"basic":{"const":[]},"token":{"const":[]},"session":{"const":[]}}}
            }}
        }
    });
    schemas["IdentityList"] =
        json!({"type":"array","items":{"$ref":"#/components/schemas/Identity"}});
    schemas["IdentityPolicies"] = json!({"type":"array","maxItems":64,"items":{"type":"object",
    "required":["domain","types","resource","actions"],"properties":{
        "domain":{"type":"string"},"types":{"type":"array","items":{"type":"string"}},
        "resource":{"type":"string"},"actions":{"type":"array","items":{"type":"string"}},
        "effect":{"enum":["allow","deny"],"default":"allow"}
    }}});
    schemas["ZoneWrite"] = json!({"type":"object","properties":{"id":{"type":"string"},
        "limits":{"type":"object","additionalProperties":{"type":"number","minimum":0}}}});
    schemas["ApplicationLog"] = json!({"description":"Console strings by default. With format=raw, records contain safe structured fields.",
    "anyOf":[{"type":"array","items":{"type":"string"}},{"type":"array","items":{"type":"object",
        "required":["ts","component","level","message"],"properties":{
            "ts":{"type":["string","null"],"format":"date-time"},"component":{"type":"string"},
            "level":{"type":"string"},"message":{"type":"string"}
        }
    }}]});
    schemas["MetricDescriptions"] = json!({"type":"array","items":{"type":"object",
        "required":["name","description","labels"],"properties":{
            "name":{"type":"string"},"description":{"type":"string"},
            "labels":{"type":"array","items":{"type":"string"}}
        }
    }});
    schemas["MetricSeries"] = json!({"type":"object","required":["timerange_sec","interval_sec","metrics"],
        "properties":{
            "timerange_sec":{"type":"integer"},"interval_sec":{"type":"integer"},
            "metrics":{"type":"array","items":{"type":"object","required":["name","labels","values"],
                "properties":{
                    "name":{"type":"string"},"labels":{"type":["object","null"],"additionalProperties":{"type":"string"}},
                    "values":{"type":"array","items":{"type":"array","minItems":2,"maxItems":2,
                        "prefixItems":[{"type":"integer","description":"Unix seconds"},{"type":"number"}],
                        "items":false
                    }}
                }
            }}
        }
    });
    schemas["MetricsQuery"] = json!({"type":"object","properties":{
        "timerange_sec":{"type":["integer","null"],"minimum":0,"default":0,
            "description":"Zero requests a current sample. A positive duration queries available history."},
        "interval_sec":{"type":["integer","null"],"minimum":0,
            "description":"Zero, null or omission uses the configured sampling interval."},
        "metrics":{"type":["array","null"],"maxItems":128,"items":{"type":"object","required":["name"],
            "properties":{"name":{"type":"string","maxLength":256},
                "labels":{"type":["object","null"],"maxProperties":16,
                    "description":"Match string labels by regular expression. Castvane also accepts glob patterns where regular expressions do not compile.",
                    "propertyNames":{"maxLength":64},"additionalProperties":{"type":"string","maxLength":256}}}}}
    }});
}

fn cluster_paths(spec: &mut Value) {
    for (suffix, methods) in [
        ("", &["get"][..]),
        ("/healthy", &["get"][..]),
        ("/events", &["post"][..]),
        ("/events/log", &["post"][..]),
        ("/events/process", &["post"][..]),
        ("/snapshot", &["get"][..]),
        ("/node", &["get"][..]),
        ("/node/{id}", &["get", "post"][..]),
        ("/node/{id}/version", &["get"][..]),
        ("/node/{id}/files", &["get"][..]),
        ("/node/{id}/process", &["get"][..]),
        ("/node/{id}/resources", &["get"][..]),
        ("/fs/{storage}", &["get"][..]),
        ("/node/{id}/state", &["get", "put"][..]),
        ("/node/{id}/fs", &["put"][..]),
        ("/node/{id}/fs/{storage}", &["get"][..]),
        (
            "/node/{id}/fs/{storage}/{path}",
            &["get", "head", "put", "delete"][..],
        ),
        ("/membership", &["put"][..]),
        ("/transfer/{id}", &["put"][..]),
        ("/leave", &["put"][..]),
        ("/tls/reload", &["put"][..]),
        ("/deployments", &["get"][..]),
        ("/reallocation", &["put"][..]),
        ("/reallocation/cancel", &["put"][..]),
        ("/process", &["get", "post"][..]),
        ("/process/{id}", &["get", "put", "delete"][..]),
        ("/process/{id}/config", &["get"][..]),
        ("/process/{id}/command", &["put"][..]),
        ("/process/{id}/state", &["get"][..]),
        ("/process/{id}/playback", &["get"][..]),
        ("/process/{id}/report", &["get"][..]),
        ("/process/{id}/probe", &["get"][..]),
        ("/process/probe", &["post"][..]),
        ("/process/{id}/metadata", &["get"][..]),
        ("/process/{id}/metadata/{key}", &["get", "put"][..]),
        ("/db/process", &["get"][..]),
        ("/db/process/{id}", &["get"][..]),
        ("/db/map/process", &["get"][..]),
        ("/db/map/reallocate", &["get"][..]),
        ("/db/node", &["get"][..]),
        ("/db/user", &["get"][..]),
        ("/db/user/{name}", &["get"][..]),
        ("/db/policies", &["get"][..]),
        ("/db/kv", &["get"][..]),
        ("/db/kv/{key}", &["get", "put", "delete"][..]),
        ("/db/locks", &["get"][..]),
        ("/db/locks/{key}", &["put", "delete"][..]),
        ("/iam/user", &["get", "post"][..]),
        ("/iam/user/{name}", &["get", "put", "delete"][..]),
        ("/iam/user/{name}/policy", &["put"][..]),
        ("/iam/reload", &["put"][..]),
        ("/iam/user/{name}/revoke", &["put"][..]),
        ("/iam/policies", &["get"][..]),
        ("/zone", &["get", "post"][..]),
        ("/zone/{id}", &["get", "put", "delete"][..]),
        ("/alias", &["get", "post", "put"][..]),
        ("/alias/rule", &["get", "put", "delete"][..]),
    ] {
        let parameters: Vec<_> = ["id", "key", "name", "storage", "path"]
            .into_iter()
            .filter(|name| suffix.contains(&format!("{{{name}}}")))
            .map(|name| json!({"name":name,"in":"path","required":true,"schema":{"type":"string"}}))
            .collect();
        for method in methods {
            spec["paths"][format!("/api/v3/cluster{suffix}")][*method] = json!({
                "tags":["Cluster"],"security":[{"bearer":[]}],"parameters":parameters,
                "description":"Administrator operations on an enabled Castvane cluster",
                "responses":{"200":{"description":"Success"},"400":error(),"401":error(),"403":error(),
                    "404":error(),"409":error(),"503":error()}
            });
        }
    }
    for suffix in ["/events", "/events/log", "/events/process"] {
        let local = spec["paths"][format!("/api/v3{suffix}")]["post"].clone();
        let operation = &mut spec["paths"][format!("/api/v3/cluster{suffix}")]["post"];
        operation["description"] = json!(
            "Subscribe to live events from reachable cluster members. Requires an administrator on the leader with quorum. NDJSON records include node_id and core_id."
        );
        operation["requestBody"] = local["requestBody"].clone();
        operation["responses"]["200"] = local["responses"]["200"].clone();
    }
    let rotation = &mut spec["paths"]["/api/v3/cluster/tls/reload"]["put"];
    rotation["description"] = json!(
        "Reload mutual TLS credentials, trust roots, and peer certificate pins from the receiving node's local cluster file. Requires that node's administrator and a writable API. Available without quorum. Existing RPC connections reconnect after activation."
    );
    rotation["responses"]["200"] = ok();
    rotation["responses"]["405"] = error();
    spec["components"]["schemas"]["ClusterPlacement"] = json!({
        "type":"object",
        "properties":{
            "affinity":{"type":["string","null"],"minLength":1,"maxLength":128,"description":"Jobs in this group use the same node within a process domain"},
            "failure_domain_group":{"type":["string","null"],"minLength":1,"maxLength":128,"description":"Jobs in this group use distinct failure_domain node labels within a process domain"},
            "capacity":{"$ref":"#/components/schemas/ClusterCapacity"}
        }
    });
    spec["components"]["schemas"]["ClusterCapacity"] = json!({
        "type":"object","properties":{
            "cpu":{"type":"integer","minimum":0,"description":"Millicores"},
            "memory":{"type":"integer","minimum":0,"description":"Bytes"},
            "processes":{"type":"integer","minimum":0},
            "gpu_memory":{"type":"object","additionalProperties":{"type":"integer","minimum":0}},
            "gpu_sessions":{"type":"object","maxProperties":16,
                "propertyNames":{"type":"string","minLength":1,"maxLength":128,"pattern":"^\\S+$"},
                "additionalProperties":{"type":"object","additionalProperties":false,
                    "properties":{"encode":{"type":"integer","minimum":0,"maximum":1024,"default":0},
                                  "decode":{"type":"integer","minimum":0,"maximum":1024,"default":0}},
                    "anyOf":[{"required":["encode"],"properties":{"encode":{"minimum":1}}},
                             {"required":["decode"],"properties":{"decode":{"minimum":1}}}]},
                "description":"Declared encode and decode session counts keyed by GPU identifier."}
        }
    });
    let resources = &mut spec["paths"]["/api/v3/cluster/node/{id}/resources"]["get"];
    resources["description"] = json!(
        "Read recent node capacity telemetry. GPU session counts are operator-defined totals advertised for visible GPU identifiers."
    );
    resources["parameters"][0]["schema"] = json!({"type":"integer","minimum":1});
    resources["responses"]["200"] = json!({
        "description":"Recent node capacity",
        "content":{"application/json":{"schema":{"type":"object","required":["observed_ms","capacity"],
            "properties":{"observed_ms":{"type":"integer","minimum":0},"capacity":{"$ref":"#/components/schemas/ClusterCapacity"}}}}}
    });
    spec["paths"]["/api/v3/cluster/node/{id}/state"]["put"]["requestBody"] = json!({
    "required":true,"content":{"application/json":{"schema":{"oneOf":[
        {"type":"object","required":["state"],"properties":{"state":{"enum":["online","maintenance","leave"]}}},
        {"type":"object","required":["draining","disabled"],"properties":{"draining":{"type":"boolean"},"disabled":{"type":"boolean"}}},
        {"type":"object","required":["failure_domain"],"properties":{"failure_domain":{
            "type":["string","null"],"description":"Set or clear the failure-domain label on a drained node with no assignments"
        }}}
    ]}}}});
    for (path, method) in [
        ("/api/v3/cluster/process", "post"),
        ("/api/v3/cluster/process/{id}", "put"),
    ] {
        let operation = &mut spec["paths"][path][method];
        operation["requestBody"] = json!({"required":true,"content":{"application/json":{"schema":{
            "type":"object","properties":{
                "placement":{"$ref":"#/components/schemas/ClusterPlacement"},
                "shared_outputs":{"type":"object","maxProperties":32,
                    "description":"Explicit network reader URL keyed by producer output ID for use by a cluster process reference.",
                    "additionalProperties":{"type":"string","format":"uri","maxLength":2048},
                    "example":{"playlist":"https://media.example.test/live/index.m3u8"}}
            }
        }}}});
        operation["description"] = json!(
            "Create or update a process on the cluster leader. Placement groups, GPU session requests and cluster references require support from every current member. A process with a lease must stop and release it before changing groups or reservations. A cross-node process reference uses the producer's shared reader URL."
        );
    }
    cluster_iam_paths(spec);
    cluster_store_paths(spec);
    spec["components"]["schemas"]["ClusterAssignmentMap"] = json!({
        "type":"object","additionalProperties":{"type":"string","pattern":"^[1-9][0-9]*$"},
        "description":"Node IDs keyed by process ID followed by @ and domain."
    });
    spec["components"]["schemas"]["ClusterStoredNodes"] = json!({"type":"array","items":{
        "type":"object","required":["id","state","updated_at"],"properties":{
            "id":{"type":"string"},"state":{"enum":["online","maintenance","offline"]},
            "updated_at":{"type":"string","format":"date-time"}
        }
    }});
    for (suffix, schema) in [
        ("/db/process", "Processes"),
        ("/db/process/{id}", "Process"),
        ("/db/map/process", "ClusterAssignmentMap"),
        ("/db/map/reallocate", "ClusterAssignmentMap"),
        ("/db/node", "ClusterStoredNodes"),
    ] {
        let operation = &mut spec["paths"][format!("/api/v3/cluster{suffix}")]["get"];
        operation["responses"]["200"]["content"] = schema_content(schema);
        if matches!(suffix, "/db/process" | "/db/process/{id}") {
            operation["description"] = json!(
                "Read committed process definitions within the caller's process policy. Use the process state endpoint for live worker observations."
            );
        }
        if suffix == "/db/process/{id}"
            && let Some(params) = operation["parameters"].as_array_mut()
        {
            params.push(json!({"name":"domain","in":"query","schema":{"type":"string"}}));
        }
    }
    spec["components"]["schemas"]["ClusterNodeVersion"] = json!({
        "type":"object",
        "required":["number","repository_commit","repository_branch","build_date","arch","compiler"],
        "properties":{
            "number":{"type":"string"}, "repository_commit":{"type":"string"},
            "repository_branch":{"type":"string"}, "build_date":{"type":"string"},
            "arch":{"type":"string"}, "compiler":{"type":"string"}
        }
    });
    let version = &mut spec["paths"]["/api/v3/cluster/node/{id}/version"]["get"];
    version["description"] = json!(
        "Read the actual build metadata from a current member. Requires an administrator on the leader with quorum."
    );
    version["parameters"][0]["schema"] = json!({"type":"integer","minimum":1});
    version["responses"]["200"] = json!({
        "description":"Node build metadata",
        "content":schema_content("ClusterNodeVersion")
    });

    spec["components"]["schemas"]["ClusterPlayback"] = json!({
        "type":"object","required":["node","epoch","http_origin"],
        "properties":{
            "node":{"type":"integer","minimum":1},
            "epoch":{"type":"integer","minimum":1},
            "http_origin":{"type":"string","format":"uri"}
        }
    });
    let playback = &mut spec["paths"]["/api/v3/cluster/process/{id}/playback"]["get"];
    playback["description"] = json!(
        "Read the HTTPS playback origin of the current running worker after a quorum-backed read. A process, worker origin, or current running owner may be unavailable."
    );
    playback["responses"]["200"] = json!({
        "description":"Running owner, lease epoch, and configured HTTPS playback origin",
        "content":schema_content("ClusterPlayback")
    });

    let enroll = &mut spec["paths"]["/api/v3/cluster/node/{id}"]["post"];
    enroll["description"] = json!(
        "Enroll a preprovisioned peer as a learner. A new enrollment must start before its configured deadline. Requires an administrator on the leader with quorum."
    );
    enroll["parameters"][0]["schema"] = json!({"type":"integer","minimum":1});
    enroll["responses"]["200"] = ok();
    enroll["responses"]["409"] = json!({"description":"Enrollment window expired or a conflicting change is in progress",
        "content":schema_content("Error")});

    let transfer = &mut spec["paths"]["/api/v3/cluster/transfer/{id}"]["put"];
    transfer["description"] = json!(
        "Transfer leadership to a current voter. Requires the leader, an administrator, quorum and a writable API."
    );
    transfer["parameters"][0]["schema"] = json!({"type":"integer","minimum":1});
    transfer["responses"]["200"] = ok();
    transfer["responses"]["405"] = error();

    let membership = &mut spec["paths"]["/api/v3/cluster/membership"]["put"];
    membership["description"] = json!(
        "Replace the voting set. Voters being removed must be drained and clear of process assignments and pending relocation reservations. Requires an administrator on the leader with quorum and a writable API."
    );
    membership["requestBody"] = json!({"required":true,"content":{"application/json":{
        "schema":{"type":"array","minItems":1,"uniqueItems":true,
            "items":{"type":"integer","minimum":1}},"example":[1,2,3]
    }}});
    membership["responses"]["200"] = ok();
    membership["responses"]["405"] = error();

    let leave = &mut spec["paths"]["/api/v3/cluster/leave"]["put"];
    leave["description"] = json!(
        "Remove a drained member with no process assignments or pending relocation reservations. Requires an administrator on the leader with quorum and a writable API. An empty body removes the receiving leader. Raft hands off leadership after the change commits. The last voter cannot leave."
    );
    leave["requestBody"] = json!({
        "content":{"application/json":{"schema":{"type":"object",
            "properties":{"id":{"type":["string","null"],"pattern":"^[0-9]*$",
                "description":"Node to remove. A missing, null or empty ID refers to the receiving leader."}}
        },"example":{"id":"4"}}}
    });
    leave["responses"]["200"] = ok();
    leave["responses"]["405"] = error();
    leave["responses"]["413"] = error();

    let relocation = &mut spec["paths"]["/api/v3/cluster/reallocation"]["put"];
    relocation["description"] = json!(
        "Change or preview process placement on the leader. A native preview uses recent telemetry and committed reservations. Legacy batches accept up to 32 process IDs, validate them before submission and use separate conditional Raft entries. A failed batch may have committed some entries. Inspect current state before retrying."
    );
    relocation["requestBody"] = json!({"required":true,"content":{"application/json":{
        "schema":{"oneOf":[{"type":"object","required":["id"],"properties":{
            "id":{"type":"string"},"node":{"type":["integer","null"],"minimum":1},
            "dry_run":{"type":"boolean","default":false}
        }},{"type":"array","maxItems":32,"items":{
            "type":"object","required":["target_node_id","process_ids"],"properties":{
                "target_node_id":{"type":"string","pattern":"^[0-9]*$",
                    "description":"Numeric Castvane node ID. An empty value selects an eligible alternate for an assigned process."},
                "process_ids":{"type":"array","maxItems":32,"items":{"type":"object","required":["id"],
                    "properties":{"id":{"type":"string"},"domain":{"type":"string","default":""}}}}
            }
        }}]},"example":{"id":"video","node":2,"dry_run":true}
    }}});
    relocation["responses"]["200"] = json!({"description":"Placement saved or preview returned",
        "content":{"application/json":{"schema":{"oneOf":[{"const":"OK"},{
            "type":"object","required":["id","requested_node","configured_node","current_node","current_epoch","pending_destination","desired","revision","eligible_nodes"],
            "properties":{"id":{"type":"string"},"requested_node":{"type":["integer","null"]},
                "configured_node":{"type":["integer","null"],"description":"Currently committed destination requirement."},
                "current_epoch":{"type":["integer","null"],"minimum":1,"description":"Epoch of the current assignment."},
                "pending_destination":{"type":["integer","null"],"minimum":1,"description":"Committed destination of a pending move."},
                "current_node":{"type":["integer","null"]},"desired":{"type":"boolean"},"revision":{"type":"integer"},
                "eligible_nodes":{"type":"array","items":{"type":"integer"}}}
        }]}}}
    });
    relocation["responses"]["405"] = error();

    let cancel = &mut spec["paths"]["/api/v3/cluster/reallocation/cancel"]["put"];
    cancel["description"] = json!(
        "Cancel a pending move on the leader using the revision and epoch returned by a placement preview. Requires a cluster administrator, quorum, and cancellation support on every member."
    );
    cancel["requestBody"] = json!({"required":true,"content":{"application/json":{
        "schema":{"type":"object","additionalProperties":false,"required":["id","revision","epoch"],
            "properties":{"id":{"type":"string"},"revision":{"type":"integer","minimum":1},
                "epoch":{"type":"integer","minimum":1}}},
        "example":{"id":"video","revision":42,"epoch":1}
    }}});
    cancel["responses"]["200"] = ok();
    cancel["responses"]["405"] = error();
    cancel["responses"]["409"] = error();

    spec["paths"]["/api/v3/cluster/node/{id}/state"]["put"]["requestBody"] = json!({
        "required":true,"content":{"application/json":{"schema":{"oneOf":[
            {"type":"object","required":["state"],"additionalProperties":false,
                "properties":{"state":{"enum":["online","maintenance","leave"]}}},
            {"type":"object","required":["draining","disabled"],"additionalProperties":false,
                "properties":{"draining":{"type":"boolean"},"disabled":{"type":"boolean"}}}
        ]}}}
    });
    spec["paths"]["/api/v3/cluster/node/{id}/state"]["put"]["responses"]["200"] = ok();
    spec["paths"]["/api/v3/cluster/node/{id}/state"]["put"]["responses"]["405"] = error();
    spec["paths"]["/api/v3/cluster/node/{id}/state"]["get"]["responses"]["200"]["content"] = json!({"application/json":{"schema":{"type":"object","required":["state","draining","disabled"],
            "properties":{"state":{"enum":["online","maintenance","offline"]},
                "draining":{"type":"boolean"},"disabled":{"type":"boolean"}}}}});
    let node_files = &mut spec["paths"]["/api/v3/cluster/node/{id}/files"]["get"];
    node_files["description"] = json!(
        "List paths by mounted storage on a reachable member. Requires an administrator on the leader with quorum."
    );
    node_files["parameters"][0]["schema"] = json!({"type":"integer","minimum":1});
    node_files["responses"]["200"] = json!({
        "description":"Node file inventory",
        "content":{"application/json":{"schema":{"type":"object","required":["last_update","files"],
            "properties":{"last_update":{"type":"integer","minimum":0},
                "files":{"type":"object","additionalProperties":{"type":"array","items":{"type":"string"}}}}
        }}}
    });
    node_files["responses"]["507"] = error();

    let processes = &mut spec["paths"]["/api/v3/cluster/node/{id}/process"]["get"];
    processes["description"] = json!(
        "List process instances on a reachable member. Requires an administrator on the leader with quorum."
    );
    processes["parameters"][0]["schema"] = json!({"type":"integer","minimum":1});
    if let Some(parameters) = processes["parameters"].as_array_mut() {
        for name in [
            "filter",
            "id",
            "reference",
            "idpattern",
            "refpattern",
            "ownerpattern",
            "domainpattern",
            "zonepattern",
        ] {
            parameters.push(json!({"name":name,"in":"query","schema":{"type":"string"}}));
        }
        for name in ["offset", "limit"] {
            parameters
                .push(json!({"name":name,"in":"query","schema":{"type":"integer","minimum":0}}));
        }
    }
    processes["responses"]["200"] = json!({
        "description":"Node process inventory",
        "content":schema_content("Processes")
    });
    processes["responses"]["507"] = error();

    let operation = &mut spec["paths"]["/api/v3/cluster/node/{id}/fs"]["put"];
    operation["description"] = json!(
        "Copy or move between mounted filesystems on one member. Requires an administrator on the current leader with quorum and a writable API."
    );
    operation["parameters"][0]["schema"] = json!({"type":"integer","minimum":1});
    operation["requestBody"] =
        json!({"required":true,"content":schema_content("StorageOperation")});
    operation["responses"]["200"] = json!({
        "description":"Operation completed",
        "content":{"application/json":{"schema":{"type":"null"}}}
    });
    for status in ["405", "408", "413", "507"] {
        operation["responses"][status] = error();
    }

    let files = &mut spec["paths"]["/api/v3/cluster/fs/{storage}"]["get"];
    files["description"] = json!(
        "List matching files across reachable members. Requires an administrator on the leader with quorum. Identical names on separate nodes are retained."
    );
    files["parameters"] = json!([
        {"name":"storage","in":"path","required":true,"schema":{"type":"string"}},
        {"name":"glob","in":"query","schema":{"type":"string"}},
        {"name":"sort","in":"query","schema":{"enum":["none","name","size","lastmod"],"default":"none"}},
        {"name":"order","in":"query","schema":{"enum":["asc","desc"],"default":"asc"}}
    ]);
    files["responses"]["200"] = json!({
        "description":"Files from reachable nodes",
        "headers":{"X-Castvane-Unavailable-Nodes":{"schema":{"type":"integer","minimum":0}}},
        "content":{"application/json":{"schema":{"type":"array","items":{"type":"object",
            "required":["name","size_bytes","last_modified"],"properties":{
                "name":{"type":"string"},"size_bytes":{"type":"integer","minimum":0},
                "last_modified":{"type":"integer","minimum":0}}
        }}}}
    });
    files["responses"]["507"] = error();
}

fn cluster_store_paths(spec: &mut Value) {
    let snapshot = &mut spec["paths"]["/api/v3/cluster/snapshot"]["get"];
    snapshot["description"] = json!(
        "Read Raft snapshot metadata from the leader with quorum. Use a private member backup for restore data."
    );
    snapshot["responses"]["200"]["content"] = json!({"application/json":{"schema":{
        "type":"object","required":["snapshot_index","applied_index"],
        "properties":{"snapshot_index":{"type":["integer","null"],"minimum":0},
            "applied_index":{"type":["integer","null"],"minimum":0}}
    }}});
    let kv = &mut spec["paths"]["/api/v3/cluster/db/kv"]["get"];
    kv["description"] = json!(
        "List committed values on the leader. The native format includes revisions. The legacy format presents string values and a zero date for the unavailable update timestamp."
    );
    kv["parameters"] = json!([store_format_parameter()]);
    kv["responses"]["200"]["content"] = json!({"application/json":{"schema":{"type":"object",
        "additionalProperties":{"oneOf":[
            {"type":"object","required":["revision","value"],"properties":{"revision":{"type":"integer"},"value":{}}},
            {"type":"object","required":["updated_at","value"],"properties":{
                "updated_at":{"type":"string","format":"date-time"},"value":{"type":"string"}}}
        ]}
    }}});
    let locks = &mut spec["paths"]["/api/v3/cluster/db/locks"]["get"];
    locks["description"] = json!(
        "List unexpired locks on the leader. The legacy format returns lock names and expiry dates. The native format includes lease owner and token."
    );
    locks["parameters"] = json!([store_format_parameter()]);
    locks["responses"]["200"]["content"] = json!({"application/json":{"schema":{"oneOf":[
        {"type":"object","additionalProperties":{"type":"object","required":["owner","token","expires_ms"],
            "properties":{"owner":{"type":"integer"},"token":{"type":"integer"},"expires_ms":{"type":"integer"}}}},
        {"type":"array","items":{"type":"object","required":["name","valid_until"],
            "properties":{"name":{"type":"string"},"valid_until":{"type":"string","format":"date-time"}}}}
    ]}}});
}

fn store_format_parameter() -> Value {
    json!({"name":"format","in":"query","schema":{"type":"string","enum":["native","legacy"],"default":"native"}})
}

fn cluster_iam_paths(spec: &mut Value) {
    for suffix in ["/iam/user", "/iam/user/{name}", "/iam/user/{name}/policy"] {
        let fields = spec["paths"][format!("/api/v3{suffix}")].clone();
        for method in ["get", "post", "put", "delete"] {
            if fields[method].is_null() {
                continue;
            }
            let mut operation = fields[method].clone();
            operation["tags"] = json!(["Cluster"]);
            operation["responses"]["409"] = error();
            operation["responses"]["503"] = error();
            spec["paths"][format!("/api/v3/cluster{suffix}")][method] = operation;
        }
    }
    for (suffix, schema) in [
        ("/iam/policies", "NamedIdentityPolicies"),
        ("/db/user", "IdentityList"),
        ("/db/user/{name}", "Identity"),
        ("/db/policies", "NamedIdentityPolicies"),
    ] {
        let operation = &mut spec["paths"][format!("/api/v3/cluster{suffix}")]["get"];
        operation["description"] = json!(
            "Read quorum-fenced IAM data in the selected domain. Account credentials are always redacted."
        );
        if let Some(params) = operation["parameters"].as_array_mut() {
            params.push(json!({"name":"domain","in":"query","schema":{"type":"string"}}));
        }
        operation["responses"]["200"]["content"] = schema_content(schema);
        if suffix.starts_with("/db/") {
            operation["responses"]["200"]["headers"]["Last-Modified"] = json!({
                "description":"HTTP date from the newest visible identity record",
                "schema":{"type":"string"}
            });
        }
    }
    for suffix in ["/iam/user/{name}/revoke", "/iam/reload"] {
        let operation = &mut spec["paths"][format!("/api/v3/cluster{suffix}")]["put"];
        operation["description"] = json!(if suffix.ends_with("reload") {
            "Confirm this node can read and validate committed IAM data. Requires an administrator."
        } else {
            "Invalidate access and refresh tokens for a replicated identity. Requires an administrator on the leader with quorum."
        });
        operation["responses"]["200"] = ok();
        operation["responses"]["405"] = error();
    }
    spec["components"]["schemas"]["NamedIdentityPolicies"] = json!({"type":"array","items":{
        "type":"object","required":["name","domain","types","resource","actions"],"properties":{
            "name":{"type":"string"},"domain":{"type":"string"},
            "types":{"type":"array","items":{"type":"string"}},"resource":{"type":"string"},
            "actions":{"type":"array","items":{"type":"string"}},"effect":{"enum":["allow","deny"],"default":"allow"}
        }
    }});
}

fn error() -> Value {
    json!({"description":"Request rejected","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Error"}}}})
}

fn ok() -> Value {
    json!({"description":"Success","content":{"application/json":{"schema":{"const":"OK"}}}})
}

fn tokens(refresh: bool) -> Value {
    let mut properties = json!({"access_token":{"type":"string"}});
    let mut required = vec!["access_token"];
    if refresh {
        properties["refresh_token"] = json!({"type":"string"});
        required.push("refresh_token");
    }
    json!({"description":"JWT response","content":{"application/json":{"schema":{"type":"object","properties":properties,"required":required}}}})
}
