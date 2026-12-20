//! 联齐消防工作台领域内核。
//!
//! 这一层不碰 IO、不碰时间源、不碰数据库、不碰网络：
//! 只有身份、因果、操作、合并规则和投影。所有行为都可被确定性测试。

pub mod clock;
pub mod entity;
pub mod ids;
pub mod ledger;
pub mod merge;
pub mod op;
pub mod value;

pub use clock::{Clock, Hlc};
pub use entity::{DELETED, Entity, LostValue};
pub use ids::{DeviceId, EntityId, Id128};
pub use ledger::{LedgerKind, LedgerOverride, LedgerRow, LedgerSource, build_rows};
pub use merge::{FieldState, Merge, Outcome, merge_field};
pub use op::{Deps, EntityKind, Hash32, Op, OpDecodeError, OpLog, Stamp};
pub use value::Value;
