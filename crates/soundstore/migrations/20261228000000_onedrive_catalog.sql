-- Additive catalog: local tracks and their filesystem paths remain unchanged.
CREATE TABLE onedrive_sources (
    account_namespace TEXT NOT NULL CHECK(length(account_namespace) > 0),
    drive_id TEXT NOT NULL CHECK(length(drive_id) > 0),
    display_name TEXT NOT NULL,
    delta_cursor TEXT CHECK(delta_cursor IS NULL OR length(delta_cursor) > 0),
    PRIMARY KEY (account_namespace, drive_id)
);

CREATE TABLE onedrive_selected_folders (
    account_namespace TEXT NOT NULL,
    drive_id TEXT NOT NULL,
    folder_id TEXT NOT NULL CHECK(length(folder_id) > 0),
    PRIMARY KEY (account_namespace, drive_id, folder_id),
    FOREIGN KEY (account_namespace, drive_id)
        REFERENCES onedrive_sources(account_namespace, drive_id) ON DELETE CASCADE
);

CREATE TABLE onedrive_items (
    account_namespace TEXT NOT NULL,
    drive_id TEXT NOT NULL,
    item_id TEXT NOT NULL CHECK(length(item_id) > 0),
    parent_item_id TEXT,
    display_path TEXT,
    title TEXT,
    kind TEXT NOT NULL CHECK(kind IN ('track', 'folder', 'unknown')),
    c_tag TEXT,
    e_tag TEXT,
    size_bytes INTEGER CHECK(size_bytes IS NULL OR size_bytes >= 0),
    state TEXT NOT NULL CHECK(state IN ('available', 'offline', 'deleted')),
    PRIMARY KEY (account_namespace, drive_id, item_id),
    FOREIGN KEY (account_namespace, drive_id)
        REFERENCES onedrive_sources(account_namespace, drive_id) ON DELETE CASCADE
);

-- Parent IDs are not foreign keys: parents may arrive on a later delta page.
CREATE INDEX onedrive_items_parent
    ON onedrive_items(account_namespace, drive_id, parent_item_id);
