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
    ObjectWriter,
    PermissionDeniedError,
    Repository,
    RunBranch,
    __version__,
)
from ledgers._records import (
    Change,
    CommitInfo,
    DeletedBranch,
    FsckProblem,
    FsckReport,
    GcReport,
    ObjectStat,
    SignatureProblem,
    SignatureReport,
)

__all__ = [
    "AlreadyExistsError",
    "AuthenticationError",
    "BranchProtectedError",
    "Catalog",
    "Change",
    "CommitCollectedError",
    "CommitInfo",
    "ConcurrentUpdateError",
    "ConflictError",
    "DeletedBranch",
    "DirtyBranchError",
    "FsckProblem",
    "FsckReport",
    "GcReport",
    "InvalidArgumentError",
    "LedgeError",
    "NoChangesError",
    "NotFoundError",
    "NothingToMergeError",
    "ObjectStat",
    "ObjectWriter",
    "PermissionDeniedError",
    "Repository",
    "RunBranch",
    "SignatureProblem",
    "SignatureReport",
    "__version__",
]

try:  # built with the `tables` feature (the default): diff_rows, write_table, read_table
    from ledgers._ledgers import RowDiff, Rows, TableReader, TypeCoercionWarning

    __all__ += ["RowDiff", "Rows", "TableReader", "TypeCoercionWarning"]
except ImportError:  # pragma: no cover
    pass
