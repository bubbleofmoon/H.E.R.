//! Test-only diagnostics for one synchronous final authority snapshot.
//! Never capture error text, input values, conversation identity or paths.
use std::cell::Cell;

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Config,
    Admission,
    Sql,
    Interrupted,
    Deadline,
    Overlay,
    FinalDeadline,
    Ready,
}

#[derive(Clone, Copy)]
struct Read {
    retry: &'static str,
    stage: Stage,
    transient: bool,
}

thread_local! {
    static CURRENT: Cell<Option<Read>> = const { Cell::new(None) };
}

pub(crate) struct Scope;

impl Scope {
    pub(crate) fn begin() -> Option<Self> {
        if !cfg!(test) && std::env::var("HER_TEST_VISUAL_READ_TRACE").as_deref() != Ok("1") {
            return None;
        }
        CURRENT.set(Some(Read {
            retry: "direct",
            stage: Stage::Config,
            transient: false,
        }));
        Some(Self)
    }

    pub(crate) fn summary(self) -> String {
        let Some(read) = CURRENT.get() else {
            unreachable!("active final read")
        };
        let stage = match read.stage {
            Stage::Config => "config",
            Stage::Admission if read.transient => "admission_transient",
            Stage::Admission => "admission",
            Stage::Sql if read.transient => "sql_transient",
            Stage::Sql => "sql",
            Stage::Interrupted => "interrupted",
            Stage::Deadline | Stage::FinalDeadline => "deadline",
            Stage::Overlay => "overlay",
            Stage::Ready => "ready",
        };
        format!("{} {stage}", read.retry)
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.set(None);
    }
}

pub(crate) fn stage(stage: Stage) {
    if let Some(mut read) = CURRENT.get() {
        // Once settings succeeded, later permission checks are separate reads.
        if matches!(read.stage, Stage::Ready | Stage::Interrupted)
            && !matches!(stage, Stage::FinalDeadline)
        {
            return;
        }
        read.stage = stage;
        CURRENT.set(Some(read));
    }
}

pub(crate) fn transient(retry: bool) {
    if let Some(mut read) = CURRENT.get() {
        if retry {
            read.retry = match read.stage {
                Stage::Admission => "admission_retry",
                Stage::Sql => "sql_retry",
                _ => return,
            };
        }
        read.transient = !retry;
        CURRENT.set(Some(read));
    }
}
