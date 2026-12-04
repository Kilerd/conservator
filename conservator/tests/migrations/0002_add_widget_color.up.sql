ALTER TABLE widgets ADD COLUMN color TEXT NOT NULL DEFAULT 'grey';
INSERT INTO widgets (name, color) VALUES ('sprocket', 'red'), ('gear', 'blue');
