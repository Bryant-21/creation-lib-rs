use crate::StageId;

pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A stage that aborted the run. The scheduler adds `stage`; bodies return their own error type.
#[derive(Debug, thiserror::Error)]
#[error("{stage}: {kind}")]
pub struct StageError {
    pub stage: StageId,
    #[source]
    pub kind: StageErrorKind,
}

#[derive(Debug, thiserror::Error)]
pub enum StageErrorKind {
    #[error(transparent)]
    Failed(BoxError),
    #[error("reads {0} without declaring it as an input")]
    UndeclaredInput(StageId),
    #[error("the product of {0} is not a {1}")]
    ProductType(StageId, &'static str),
    #[error("the product of {0} is still borrowed by another stage")]
    ProductShared(StageId),
}

impl StageError {
    pub(crate) fn wrap(stage: StageId, error: BoxError) -> Self {
        let kind = match error.downcast::<StageErrorKind>() {
            Ok(kind) => *kind,
            Err(error) => StageErrorKind::Failed(error),
        };
        Self { stage, kind }
    }

    pub fn downcast<E: std::error::Error + 'static>(self) -> Result<E, Self> {
        match self.kind {
            StageErrorKind::Failed(error) => match error.downcast::<E>() {
                Ok(error) => Ok(*error),
                Err(error) => Err(Self { stage: self.stage, kind: StageErrorKind::Failed(error) }),
            },
            kind => Err(Self { stage: self.stage, kind }),
        }
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum GraphError {
    #[error("stage {0} is added twice")]
    Duplicate(StageId),
    /// Inputs must be added first, so the declaration order is always a topological order.
    #[error("stage {stage} reads {input}, which is not added before it")]
    UnknownInput { stage: StageId, input: StageId },
}
