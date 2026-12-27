//! 把配置文件里已经下线或旧版本自动写入的取值改写成现在的：只由设置程序启动时调，输入法进程只读配置、不写。

use std::path::Path;

use toml_edit::DocumentMut;

use super::{Config, ConfigError, LocalModel, section_table, write_file};

/// 旧 `input_log = true` 被重置时补在它上面的说明，免得手改配置的人以为是自己关的。
const INPUT_LOG_MIGRATION_COMMENT: &str = "# 升级迁移：旧版本自动写入的 true 已重置为 false（不能当作主动同意）；需要记录请在设置「高级」页打开\n";

/// 迁移标记那一行的说明，与模板里的说法一致。
const INPUT_LOG_MIGRATED_COMMENT: &str =
    "# 输入日志迁移标记：有这一行后 input_log 的取值照常保留；不要删，删了会再触发一次迁移\n";

impl Config {
    /// 配置文件里写着旧取值就原地改成现在的，返回改没改；没有文件或没有这类取值什么都不做。
    ///
    /// 现在有两项：`[model] name = "zhiwei"`（含章·知微已下线）改成 `tongbian`，不改写也能读
    /// （serde 按通变读），改写是让文件里不再留着下线的名字；没有 `[general] input_log_migrated`
    /// 的旧配置把 `input_log` 重置为 `false` 并补上标记——旧版本模板自动写 `true`，不能当用户
    /// 主动同意（读取侧 [`Config::load`] 已先按关处理，这里把文件也改成一致）。迁移只做一次：
    /// 标记在文件里之后，用户再打开 `input_log` 就照常保留，不会再被重置。
    /// 配置本身读不进（语法错、已知键类型错）时不碰文件：设置程序按缺省值打开并提示，
    /// 等用户修好再迁，不能在坏文件上先落一笔改写。
    pub fn rewrite_retired_values(path: &Path) -> Result<bool, ConfigError> {
        let source = match std::fs::read_to_string(path) {
            Ok(source) => source,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        if toml::from_str::<Config>(&source).is_err() {
            return Ok(false);
        }
        let mut document: DocumentMut = source.parse().map_err(|source| ConfigError::Edit {
            path: path.to_owned(),
            source: Box::new(source),
        })?;
        let retired = document
            .get("model")
            .and_then(|model| model.get("name"))
            .and_then(|name| name.as_str())
            == Some("zhiwei");
        if retired {
            section_table(&mut document, "model")["name"] =
                toml_edit::value(LocalModel::Tongbian.key());
        }
        let migrate_input_log = document
            .get("general")
            .and_then(|general| general.get("input_log_migrated"))
            .and_then(|migrated| migrated.as_bool())
            != Some(true);
        if migrate_input_log {
            let general = section_table(&mut document, "general");
            let was_on = general
                .get("input_log")
                .and_then(|input_log| input_log.as_bool())
                == Some(true);
            general["input_log"] = toml_edit::value(false);
            if was_on && let Some(mut key) = general.key_mut("input_log") {
                let prefix = key
                    .leaf_decor_mut()
                    .prefix()
                    .map(|prefix| prefix.as_str().unwrap_or_default().to_owned())
                    .unwrap_or_default();
                key.leaf_decor_mut()
                    .set_prefix(format!("{prefix}{INPUT_LOG_MIGRATION_COMMENT}"));
            }
            general["input_log_migrated"] = toml_edit::value(true);
            if let Some(mut key) = general.key_mut("input_log_migrated") {
                key.leaf_decor_mut().set_prefix(INPUT_LOG_MIGRATED_COMMENT);
            }
        }
        if retired || migrate_input_log {
            write_file(path, &document.to_string())?;
        }
        Ok(retired || migrate_input_log)
    }
}
