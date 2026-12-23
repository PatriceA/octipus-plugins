# Memo

**Test fixture.** A plugin that declares a per-user store, used by this
repository's tests. Its server only lists its tools. It is never published.

Remember short texts for the user who asks, and recall them. Each user's
memos are kept by Octipus in the plugin's store (`store: {}`, the default
5 MB per user), never in the data directory, which every user of the
install shares.
