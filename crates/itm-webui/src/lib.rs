//! 联齐消防工作台 · 网页界面（旧版前端 + 天花板内核）。
//! 库部分供集成测试与未来的其他宿主复用。
#![recursion_limit = "256"]

pub mod adapter;
pub mod bridge;
pub mod export;
pub mod sync_service;
pub mod tasks;
pub mod update_service;
pub mod photo_store;
pub mod xlsx_reader;
pub mod tray;
