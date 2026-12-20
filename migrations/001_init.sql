CREATE TABLE snapshots (
    id TEXT PRIMARY KEY,
    instance_id TEXT NOT NULL,
    student_id TEXT NOT NULL,
    captured_ms INTEGER NOT NULL,
    fixture_digest TEXT NOT NULL,
    UNIQUE (instance_id, student_id, captured_ms)
) STRICT;

CREATE TABLE courses (
    snapshot_id TEXT NOT NULL REFERENCES snapshots(id),
    id TEXT NOT NULL,
    title TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, id)
) STRICT;

CREATE TABLE coverage (
    snapshot_id TEXT NOT NULL,
    course_id TEXT NOT NULL,
    assignments_complete INTEGER NOT NULL CHECK (assignments_complete IN (0, 1)),
    grading_complete INTEGER NOT NULL CHECK (grading_complete IN (0, 1)),
    rubric_accessible INTEGER NOT NULL CHECK (rubric_accessible IN (0, 1)),
    note TEXT,
    PRIMARY KEY (snapshot_id, course_id),
    FOREIGN KEY (snapshot_id, course_id) REFERENCES courses(snapshot_id, id)
) STRICT;

CREATE TABLE grading_policies (
    snapshot_id TEXT NOT NULL,
    course_id TEXT NOT NULL,
    model TEXT NOT NULL,
    rounding_places INTEGER,
    unsupported_rules TEXT NOT NULL,
    source_label TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, course_id),
    FOREIGN KEY (snapshot_id, course_id) REFERENCES courses(snapshot_id, id)
) STRICT;

CREATE TABLE letter_cutoffs (
    snapshot_id TEXT NOT NULL,
    course_id TEXT NOT NULL,
    letter TEXT NOT NULL,
    percentage TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, course_id, letter),
    FOREIGN KEY (snapshot_id, course_id) REFERENCES grading_policies(snapshot_id, course_id)
) STRICT;

CREATE TABLE assignment_groups (
    snapshot_id TEXT NOT NULL,
    course_id TEXT NOT NULL,
    id TEXT NOT NULL,
    title TEXT NOT NULL,
    weight_percent TEXT,
    PRIMARY KEY (snapshot_id, course_id, id),
    FOREIGN KEY (snapshot_id, course_id) REFERENCES courses(snapshot_id, id)
) STRICT;

CREATE TABLE assignments (
    snapshot_id TEXT NOT NULL,
    course_id TEXT NOT NULL,
    id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    title TEXT NOT NULL,
    points_possible TEXT,
    effective_due_at TEXT,
    availability TEXT NOT NULL,
    counts_toward_grade INTEGER NOT NULL CHECK (counts_toward_grade IN (0, 1)),
    PRIMARY KEY (snapshot_id, course_id, id),
    FOREIGN KEY (snapshot_id, course_id, group_id)
        REFERENCES assignment_groups(snapshot_id, course_id, id)
) STRICT;

CREATE TABLE submissions (
    snapshot_id TEXT NOT NULL,
    course_id TEXT NOT NULL,
    assignment_id TEXT NOT NULL,
    state TEXT NOT NULL,
    posted_score TEXT,
    PRIMARY KEY (snapshot_id, course_id, assignment_id),
    FOREIGN KEY (snapshot_id, course_id, assignment_id)
        REFERENCES assignments(snapshot_id, course_id, id)
) STRICT;

CREATE TABLE due_date_claims (
    snapshot_id TEXT NOT NULL,
    course_id TEXT NOT NULL,
    assignment_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    due_at TEXT NOT NULL,
    source_label TEXT NOT NULL,
    excerpt TEXT,
    PRIMARY KEY (snapshot_id, course_id, assignment_id, kind),
    FOREIGN KEY (snapshot_id, course_id, assignment_id)
        REFERENCES assignments(snapshot_id, course_id, id)
) STRICT;
