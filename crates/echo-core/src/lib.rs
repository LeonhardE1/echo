//! Echo 的纯逻辑层：数据库、统计、日期换算、配置、IPC 协议，以及换算文案、成就、报告、提醒 / 仪式状态机、数据导出。
//!
//! 这里没有任何 Win32 依赖，所有逻辑都可以直接单元测试。
//!
//! 隐私红线：本 crate 的任何结构都只保存「计数」，不保存按键内容或按键顺序。

pub mod achievements;
pub mod config;
pub mod convert;
pub mod daytime;
pub mod db;
pub mod export;
pub mod festival;
pub mod import;
pub mod ipc;
pub mod log;
pub mod model;
pub mod notifications;
pub mod paths;
pub mod reminder;
pub mod report;
pub mod stats;
pub mod update;

#[cfg(test)]
pub(crate) mod testutil;

pub use db::{Db, DbError};
