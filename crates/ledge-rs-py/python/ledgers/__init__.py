"""ledgers: Python bindings for ledge-rs, Git-style version control for data lakes."""

from ledgers._ledgers import (
    AlreadyExistsError,
    AuthenticationError,
    BranchProtectedError,
    Catalog,
    CommitCollectedError,
    CommitCombinedWarning,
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
    "CommitCombinedWarning",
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

try:  # built with the `tables` feature (the default): diff_rows, write_table, read_table
    from ledgers._ledgers import RowDiff, Rows, TableReader, TypeCoercionWarning

    __all__ += ["RowDiff", "Rows", "TableReader", "TypeCoercionWarning"]
except ImportError:  # pragma: no cover
    pass
