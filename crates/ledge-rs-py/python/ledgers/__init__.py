"""ledgers: Python bindings for ledge-rs, Git-style version control for data lakes."""

from ledgers._ledgers import (
    AlreadyExistsError,
    AuthenticationError,
    BranchProtectedError,
    Catalog,
    CommitCollectedError,
    ConcurrentUpdateError,
    ConflictError,
    DirtyBranchError,
    InvalidArgumentError,
    LedgeError,
    NoChangesError,
    NotFoundError,
    NothingToMergeError,
    PermissionDeniedError,
    Repository,
    __version__,
)

__all__ = [
    "AlreadyExistsError",
    "AuthenticationError",
    "BranchProtectedError",
    "Catalog",
    "CommitCollectedError",
    "ConcurrentUpdateError",
    "ConflictError",
    "DirtyBranchError",
    "InvalidArgumentError",
    "LedgeError",
    "NoChangesError",
    "NotFoundError",
    "NothingToMergeError",
    "PermissionDeniedError",
    "Repository",
    "__version__",
]

try:  # built with the `tables` feature (the default): Repository.diff_rows
    from ledgers._ledgers import RowDiff, Rows

    __all__ += ["RowDiff", "Rows"]
except ImportError:  # pragma: no cover
    pass
