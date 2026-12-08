CREATE TABLE IF NOT EXISTS obsidian_tasks (
    id BINARY(32) PRIMARY KEY,
    note_path TEXT NOT NULL,
    line_no BIGINT UNSIGNED NOT NULL,
    status ENUM('TODO', 'IN_PROGRESS', 'DONE', 'CANCELLED') NOT NULL,
    description LONGTEXT NOT NULL,
    task_time TIME NOT NULL,
    start_date DATE NULL,
    scheduled_date DATE NULL,
    due_date DATE NULL,
    recurrence TEXT NULL,
    next_notice_time DATETIME NULL,
    active BOOLEAN NOT NULL DEFAULT TRUE,
    INDEX ix_start (status, start_date),
    INDEX ix_scheduled (status, scheduled_date),
    INDEX ix_due (status, due_date)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE TABLE IF NOT EXISTS obsidian_reminders (
    task_id BINARY(32) NOT NULL,
    scheduled_at BIGINT NOT NULL,
    sent_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (task_id, scheduled_at),
    INDEX ix_scheduled_at (scheduled_at)
) ENGINE=InnoDB;
