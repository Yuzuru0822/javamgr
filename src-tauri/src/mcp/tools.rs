use serde_json::{json, Map, Value};

pub const TOOL_NAMES: [&str; 16] = [
    "list_projects",
    "get_status",
    "start_project",
    "stop_project",
    "restart_project",
    "read_logs",
    "search_logs",
    "list_jdks",
    "list_mavens",
    "create_project",
    "update_project",
    "delete_project",
    "start_all_projects",
    "stop_all_projects",
    "scan_jars",
    "batch_create_projects",
];

const PROJECT_DESCRIPTION: &str = "项目 id、精确名称、大小写不敏感名称或唯一名称前缀";

fn project_arg() -> Value {
    json!({"type":"string","minLength":1,"description":PROJECT_DESCRIPTION})
}

fn stop_timeout_arg() -> Value {
    json!({
        "type":"integer",
        "minimum":100,
        "maximum":120000,
        "default":8000,
        "description":"停止超时毫秒数（进程树终止 + 存活确认的总预算，默认 8000）"
    })
}

fn string_array(description: &str) -> Value {
    json!({"type":"array","items":{"type":"string"},"default":[],"description":description})
}

fn optional_string_array(description: &str) -> Value {
    json!({"type":"array","items":{"type":"string"},"description":description})
}

fn string_record(default: bool, description: &str) -> Value {
    let mut schema =
        json!({"type":"object","additionalProperties":{"type":"string"},"description":description});
    if default {
        schema["default"] = json!({});
    }
    schema
}

fn encoding_override(nullable: bool) -> Value {
    let mut schema = json!({"type":"string","enum":["auto","utf8","gbk"]});
    if nullable {
        json!({"anyOf":[schema,{"type":"null"}],"description":"stdout 编码覆盖；null=清除；缺省=不变"})
    } else {
        schema["description"] = json!("可选：stdout 编码覆盖（auto=自动检测）");
        schema
    }
}

fn nullable_string(description: &str) -> Value {
    json!({"anyOf":[{"type":"string","minLength":1},{"type":"null"}],"description":description})
}

fn object_schema(properties: Value, required: &[&str]) -> Value {
    let mut schema = json!({
        "type":"object",
        "properties":properties,
        "additionalProperties":false,
        "$schema":"http://json-schema.org/draft-07/schema#"
    });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

fn empty_object_schema() -> Value {
    json!({"type":"object","properties":{}})
}

fn tool(name: &str, title: &str, description: &str, input_schema: Value) -> Value {
    json!({"name":name,"title":title,"description":description,"inputSchema":input_schema})
}

pub fn is_known_tool(name: &str) -> bool {
    TOOL_NAMES.contains(&name)
}

/// Manually versioned equivalent of the Electron Zod schemas. Keeping these definitions
/// independent of a schema generator makes the MCP wire contract stable across Rust upgrades.
pub fn tool_definitions() -> Vec<Value> {
    let create_schema = object_schema(
        json!({
            "name":{"type":"string","minLength":1,"description":"项目名称（面板展示）"},
            "jarPath":{"type":"string","minLength":1,"description":"预构建 jar 的绝对路径"},
            "jdkId":{"type":"string","minLength":1,"description":"绑定的 JDK id（可用 list_jdks 查询候选）"},
            "jvmArgs":string_array("JVM 参数（如 -Xmx512m），默认空"),
            "programArgs":string_array("程序参数（跟在 -jar xxx.jar 之后），默认空"),
            "envVars":string_record(true,"环境变量（追加到进程 env，JAVA_HOME 由 jdkId 注入），默认空"),
            "logFilePath":{"type":"string","minLength":1,"description":"可选：日志文件路径（配置则 tail 该文件含轮转跟随，否则捕获 stdout）"},
            "encodingOverride":encoding_override(false),
            "mavenId":{"type":"string","minLength":1,"description":"可选：绑定的 Maven id（构建配置；可用 list_mavens 查询候选）"},
            "buildCommand":{"type":"string","minLength":1,"description":"可选：maven 构建命令（如 clean package -DskipTests），依赖 mavenId"},
            "buildDir":{"type":"string","minLength":1,"description":"可选：构建工作目录（含 pom.xml）；缺省自动：jar 在 target\\ 下取上级，否则 jar 所在目录"}
        }),
        &["name", "jarPath", "jdkId"],
    );

    let update_schema = object_schema(
        json!({
            "project":project_arg(),
            "name":{"type":"string","minLength":1,"description":"新项目名称"},
            "jarPath":{"type":"string","minLength":1,"description":"新 jar 绝对路径"},
            "jdkId":{"type":"string","minLength":1,"description":"新绑定的 JDK id（可用 list_jdks 查询候选）"},
            "jvmArgs":optional_string_array("JVM 参数整体替换"),
            "programArgs":optional_string_array("程序参数整体替换"),
            "envVars":string_record(false,"环境变量整体替换"),
            "logFilePath":nullable_string("新日志文件路径；null=清除改走 stdout 捕获；缺省=不变"),
            "encodingOverride":encoding_override(true),
            "mavenId":nullable_string("新绑定的 Maven id（可用 list_mavens 查询候选）；null=清除构建绑定；缺省=不变"),
            "buildCommand":nullable_string("新构建命令；null=清除；缺省=不变"),
            "buildDir":nullable_string("新构建工作目录；null=清除（回到自动推断）；缺省=不变")
        }),
        &["project"],
    );

    let mut batch_item = object_schema(
        json!({
            "name":{"type":"string","minLength":1,"description":"项目名称"},
            "jarPath":{"type":"string","minLength":1,"description":"jar 绝对路径（可来自 scan_jars 结果的 path）"},
            "jdkId":{"type":"string","minLength":1,"description":"绑定的 JDK id（可用 list_jdks 查询候选）"},
            "jvmArgs":string_array("JVM 参数，默认空"),
            "programArgs":string_array("程序参数，默认空"),
            "envVars":string_record(true,"环境变量，默认空"),
            "logFilePath":{"type":"string","minLength":1,"description":"可选：日志文件路径"},
            "encodingOverride":{"type":"string","enum":["auto","utf8","gbk"],"description":"可选：stdout 编码覆盖"}
        }),
        &["name", "jarPath", "jdkId"],
    );
    if let Some(map) = batch_item.as_object_mut() {
        map.remove("$schema");
    }
    tool_definitions_with_batch(batch_item, create_schema, update_schema)
}

fn tool_definitions_with_batch(
    batch_item: Value,
    create_schema: Value,
    update_schema: Value,
) -> Vec<Value> {
    vec![
        tool(
            "list_projects",
            "列出纳管项目",
            "列出全部纳管项目及实时运行状态（状态/pid/uptime/退出码）。无需参数。",
            empty_object_schema(),
        ),
        tool(
            "get_status",
            "查询项目状态",
            "查询单个项目的实时运行状态（STARTING/RUNNING/STOPPED/ABNORMAL_EXIT，含 pid/启动时间/uptime/退出码）。",
            object_schema(json!({"project":project_arg()}), &["project"]),
        ),
        tool(
            "start_project",
            "启动项目",
            "启动项目。幂等：已在运行/启动中时返回现有 pid，不会重复启动。并发请求经项目操作队列串行化。",
            object_schema(json!({"project":project_arg()}), &["project"]),
        ),
        tool(
            "stop_project",
            "停止项目",
            "停止项目并终止整棵进程树（含派生子进程）。已停止时幂等返回成功。timeoutMs 为停止超时（默认 8000ms）。WMI 病态宿主下自动降级为仅终止主进程（返回 note 说明，子进程可能残留）。",
            object_schema(json!({"project":project_arg(),"timeoutMs":stop_timeout_arg()}), &["project"]),
        ),
        tool(
            "restart_project",
            "重启项目",
            "原子重启：先停止并等待进程树死亡，再启动；整段操作串行执行，期间不插入同项目其他操作。适用于\"重启后看错误日志\"场景。",
            object_schema(json!({"project":project_arg(),"stopTimeoutMs":stop_timeout_arg()}), &["project"]),
        ),
        tool(
            "read_logs",
            "读取日志尾部",
            "读取项目最近日志行（默认 200 行）。source=auto 按项目配置路由（配置了日志文件→tail 文件，否则→捕获的 stdout 落盘）。",
            object_schema(json!({
                "project":project_arg(),
                "lines":{"type":"integer","minimum":1,"maximum":10000,"default":200,"description":"读取尾部行数（默认 200）"},
                "source":{"type":"string","enum":["auto","file","stdout"],"default":"auto","description":"日志来源：auto=按项目配置路由；file=配置的日志文件；stdout=捕获的标准输出"}
            }), &["project"]),
        ),
        tool(
            "search_logs",
            "检索日志",
            "按关键字（不区分大小写子串）/级别/时间范围（ISO 8601）检索项目日志，可带上下文行；返回 {matches:[{lineNo,text,timestamp?}],truncated}。",
            object_schema(json!({
                "project":project_arg(),
                "keyword":{"type":"string","minLength":1,"description":"不区分大小写的子串关键字"},
                "level":{"type":"string","enum":["TRACE","DEBUG","INFO","WARN","ERROR","FATAL"],"description":"日志级别过滤"},
                "startTime":{"type":"string","description":"时间范围起点（ISO 8601）"},
                "endTime":{"type":"string","description":"时间范围终点（ISO 8601）"},
                "maxResults":{"type":"integer","minimum":1,"maximum":10000,"default":200,"description":"命中上限（默认 200）"},
                "contextLines":{"type":"integer","minimum":0,"maximum":50,"default":0,"description":"每条命中的上下邻行数（默认 0）"}
            }), &["project"]),
        ),
        tool(
            "list_jdks",
            "列出 JDK",
            "列出全部已注册 JDK（id/名称/路径/版本/发行方）。create_project / update_project 的 jdkId 从此处获取。",
            empty_object_schema(),
        ),
        tool(
            "list_mavens",
            "列出 Maven",
            "列出全部已注册 Maven（id/名称/路径/版本/settings.xml/本地仓库）。create_project / update_project 构建配置的 mavenId 从此处获取；项目的 buildCommand（如 clean package -DskipTests）配合此 mavenId 使用。",
            empty_object_schema(),
        ),
        tool(
            "create_project",
            "新建项目",
            "注册一个预构建 jar 项目到面板（与 GUI「新建项目」等价）。jvmArgs/programArgs/envVars 缺省为空；logFilePath 配置后日志走文件 tail，否则捕获 stdout。返回含新项目 id 的完整配置。",
            create_schema,
        ),
        tool(
            "update_project",
            "编辑项目",
            "修改项目配置（与 GUI「编辑」等价）。仅传需变更的字段，缺省字段沿用现值；logFilePath/encodingOverride 传 null 清除。运行中项目的 jarPath/jdkId/参数类变更需重启后生效（logFilePath 变更即时切换日志路由）。",
            update_schema,
        ),
        tool(
            "delete_project",
            "删除项目",
            "从面板移除项目纳管（与 GUI「删除」等价）。项目运行中时必须携带 confirm=true（先停止进程树再删除）；confirm=false 对运行中项目返回错误。已停止项目直接删除。",
            object_schema(json!({"project":project_arg(),"confirm":{"type":"boolean","description":"运行中项目必须携带 true（先停止进程树再删除）；false 时运行中项目拒绝删除"}}), &["project","confirm"]),
        ),
        tool(
            "start_all_projects",
            "全部启动",
            "启动全部纳管项目（与 GUI「全部启动」等价）。单项失败不中断后续；返回 {results:[{id,ok,error?}]} 汇总，失败项详见各自 error。空列表返回空 results。",
            object_schema(json!({}), &[]),
        ),
        tool(
            "stop_all_projects",
            "全部停止",
            "停止全部运行中的项目并终止进程树（与 GUI「全部停止」等价）。单项失败不中断后续；返回 {results:[{id,ok,error?}]} 汇总。",
            object_schema(json!({}), &[]),
        ),
        tool(
            "scan_jars",
            "扫描目录 jar",
            "递归扫描指定目录下的 *.jar（与 GUI「扫描导入」等价）。返回 {jars:[{path,suggestedName,sizeBytes,mtimeIso,alreadyManaged}],truncated,skippedDirs}；suggestedName 可直接作为 batch_create_projects 的 name，alreadyManaged=true 的条目建议跳过。上限 1000 个（truncated=true 表示截断）。",
            object_schema(json!({"rootDir":{"type":"string","minLength":1,"description":"扫描根目录（绝对路径，递归子目录收集 *.jar）"}}), &["rootDir"]),
        ),
        tool(
            "batch_create_projects",
            "批量创建项目",
            "批量注册项目（与 GUI「扫描导入」批量纳管等价，典型流程：scan_jars → 组装清单 → 本工具）。逐条校验 jdkId 与 skipExisting（jarPath 已被现有项目引用时默认跳过并计 skipped），单项失败不中断；返回 {created,skipped,failed,results:[{index,name,ok,id?,skipped?,error?}]}。",
            object_schema(json!({
                "projects":{"type":"array","items":batch_item,"minItems":1,"maxItems":200,"description":"批量创建的项目清单（1–200 条，与 GUI「扫描导入」批量纳管等价）"},
                "skipExisting":{"type":"boolean","default":true,"description":"跳过 jarPath 已被现有项目引用的条目（幂等导入，默认 true）"}
            }), &["projects"]),
        ),
    ]
}

fn insert_default(arguments: &mut Map<String, Value>, key: &str, value: Value) {
    arguments.entry(key.to_owned()).or_insert(value);
}

/// Zod applied these defaults before entering the original handlers. Preserve that behavior
/// before delegating to the shared application dispatcher.
pub fn apply_tool_defaults(name: &str, arguments: Value) -> Result<Value, String> {
    let Value::Object(mut arguments) = arguments else {
        return Err("arguments must be an object".to_owned());
    };
    match name {
        "stop_project" => insert_default(&mut arguments, "timeoutMs", json!(8000)),
        "restart_project" => insert_default(&mut arguments, "stopTimeoutMs", json!(8000)),
        "read_logs" => {
            insert_default(&mut arguments, "lines", json!(200));
            insert_default(&mut arguments, "source", json!("auto"));
        }
        "search_logs" => {
            insert_default(&mut arguments, "maxResults", json!(200));
            insert_default(&mut arguments, "contextLines", json!(0));
        }
        "create_project" => apply_create_defaults(&mut arguments),
        "batch_create_projects" => {
            insert_default(&mut arguments, "skipExisting", json!(true));
            if let Some(Value::Array(projects)) = arguments.get_mut("projects") {
                for project in projects {
                    if let Value::Object(project) = project {
                        apply_create_defaults(project);
                    }
                }
            }
        }
        _ => {}
    }
    Ok(Value::Object(arguments))
}

fn apply_create_defaults(arguments: &mut Map<String, Value>) {
    insert_default(arguments, "jvmArgs", json!([]));
    insert_default(arguments, "programArgs", json!([]));
    insert_default(arguments, "envVars", json!({}));
}

/// Validate the same declared schemas returned by tools/list. This intentionally supports
/// the JSON Schema keywords used above rather than maintaining a second set of tool rules.
pub fn validate_tool_arguments(name: &str, arguments: &Value) -> Result<(), String> {
    let schema = tool_definitions()
        .into_iter()
        .find(|tool| tool["name"].as_str() == Some(name))
        .and_then(|tool| tool.get("inputSchema").cloned())
        .ok_or_else(|| format!("missing declared input schema for {name}"))?;
    validate_schema(arguments, &schema, "$")
}

fn validate_schema(value: &Value, schema: &Value, path: &str) -> Result<(), String> {
    if let Some(alternatives) = schema.get("anyOf").and_then(Value::as_array) {
        if alternatives
            .iter()
            .any(|alternative| validate_schema(value, alternative, path).is_ok())
        {
            return Ok(());
        }
        return Err(format!("{path}: value does not match anyOf schemas"));
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        if !allowed.contains(value) {
            return Err(format!("{path}: value is not in enum"));
        }
    }
    let Some(kind) = schema.get("type").and_then(Value::as_str) else {
        return Ok(());
    };
    match kind {
        "object" => {
            let object = value
                .as_object()
                .ok_or_else(|| format!("{path}: expected object"))?;
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !object.contains_key(key) {
                        return Err(format!("{path}: missing required property {key}"));
                    }
                }
            }
            let properties = schema.get("properties").and_then(Value::as_object);
            for (key, value) in object {
                let child_path = format!("{path}.{key}");
                if let Some(property) = properties.and_then(|properties| properties.get(key)) {
                    validate_schema(value, property, &child_path)?;
                    continue;
                }
                match schema.get("additionalProperties") {
                    Some(Value::Bool(false)) => {
                        return Err(format!("{path}: additionalProperties is false ({key})"));
                    }
                    Some(additional @ Value::Object(_)) => {
                        validate_schema(value, additional, &child_path)?;
                    }
                    _ => {}
                }
            }
        }
        "array" => {
            let array = value
                .as_array()
                .ok_or_else(|| format!("{path}: expected array"))?;
            if let Some(minimum) = schema.get("minItems").and_then(Value::as_u64) {
                if array.len() < minimum as usize {
                    return Err(format!("{path}: fewer than minItems {minimum}"));
                }
            }
            if let Some(maximum) = schema.get("maxItems").and_then(Value::as_u64) {
                if array.len() > maximum as usize {
                    return Err(format!("{path}: more than maxItems {maximum}"));
                }
            }
            if let Some(items) = schema.get("items") {
                for (index, value) in array.iter().enumerate() {
                    validate_schema(value, items, &format!("{path}[{index}]"))?;
                }
            }
        }
        "string" => {
            let text = value
                .as_str()
                .ok_or_else(|| format!("{path}: expected string"))?;
            if let Some(minimum) = schema.get("minLength").and_then(Value::as_u64) {
                if text.chars().count() < minimum as usize {
                    return Err(format!("{path}: shorter than minLength {minimum}"));
                }
            }
        }
        "integer" => {
            let number = value
                .as_f64()
                .filter(|number| number.fract() == 0.0)
                .ok_or_else(|| format!("{path}: expected integer"))?;
            if let Some(minimum) = schema.get("minimum").and_then(Value::as_f64) {
                if number < minimum {
                    return Err(format!("{path}: below minimum {minimum}"));
                }
            }
            if let Some(maximum) = schema.get("maximum").and_then(Value::as_f64) {
                if number > maximum {
                    return Err(format!("{path}: above maximum {maximum}"));
                }
            }
        }
        "boolean" if !value.is_boolean() => {
            return Err(format!("{path}: expected boolean"));
        }
        "null" if !value.is_null() => {
            return Err(format!("{path}: expected null"));
        }
        "boolean" | "null" => {}
        other => return Err(format!("{path}: unsupported schema type {other}")),
    }
    Ok(())
}
