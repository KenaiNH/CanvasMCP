CREATE TABLE assignment_pages (
    instance_id TEXT NOT NULL,
    student_id TEXT NOT NULL,
    course_id TEXT NOT NULL,
    assignment_id TEXT NOT NULL,
    captured_ms INTEGER NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (instance_id, student_id, course_id, assignment_id)
) STRICT;
