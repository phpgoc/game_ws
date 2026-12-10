use std::{
    any::Any,
    panic::{AssertUnwindSafe, catch_unwind},
};

/// 丢弃已捕获的回调异常，同时隔离其载荷析构中的二次异常。
pub(super) fn discard_callback_panic(payload: Box<dyn Any + Send>) {
    if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        // 二次载荷也可能在析构时继续 panic。只保留这一个异常对象，
        // 不递归析构不可信载荷；普通异常载荷仍正常释放。
        std::mem::forget(secondary);
    }
}

/// 仅用于失败后整房终止或停止的边界，不能据此恢复受损游戏状态。
pub(super) fn catch_callback<T>(callback: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(callback)) {
        Ok(result) => Some(result),
        Err(payload) => {
            discard_callback_panic(payload);
            None
        }
    }
}

#[cfg(test)]
mod tests;
