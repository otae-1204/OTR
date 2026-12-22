use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::lost_history::LogFormat;
use crate::model::UsageRecord;
use crate::providers::{claude_code, codex, zcode, AgentProvider, ScanCtx};
use crate::settings::CustomAgentConfig;

/// 用户自定义 Agent:按所选格式复用内置解析器,数据目录由用户指定
pub struct CustomProvider {
    cfg: CustomAgentConfig,
}

impl CustomProvider {
    pub fn new(cfg: CustomAgentConfig) -> Self {
        Self { cfg }
    }
}

impl AgentProvider for CustomProvider {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn display_name(&self) -> &str {
        &self.cfg.name
    }

    fn detect(&self) -> bool {
        Path::new(&self.cfg.dir).is_dir()
    }

    fn watch_paths(&self) -> Vec<PathBuf> {
        vec![PathBuf::from(&self.cfg.dir)]
    }

    /// 跟随所选格式的内置解析器:内置解析器修正统计口径后,自定义 Agent 也要跟着重建,
    /// 否则它一直是默认的 1,旧数字永远不会被纠正。
    fn parser_version(&self) -> u64 {
        match self.cfg.kind() {
            "codex" => codex::PARSER_VERSION,
            "zcode" => zcode::PARSER_VERSION,
            _ => claude_code::PARSER_VERSION,
        }
    }

    fn log_format(&self) -> Option<LogFormat> {
        Some(match self.cfg.kind() {
            "codex" => LogFormat::Codex,
            "zcode" => LogFormat::Zcode,
            _ => LogFormat::ClaudeCode,
        })
    }

    fn scan(&self, ctx: &mut ScanCtx) -> Result<Vec<UsageRecord>> {
        let root = PathBuf::from(&self.cfg.dir);
        match self.cfg.kind() {
            "codex" => codex::scan_roots(&[root], &self.cfg.id, ctx),
            "zcode" => zcode::scan_root(&root, &self.cfg.id, ctx),
            // 默认按 Claude Code 布局解析(fork 类产品大多是这个格式)
            _ => claude_code::scan_root(&root, &self.cfg.id, ctx),
        }
    }
}
