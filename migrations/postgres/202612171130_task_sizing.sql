ALTER TABLE tasks ADD COLUMN size TEXT NOT NULL DEFAULT 'M' CHECK (size IN ('XS','S','M','L','XL'));
ALTER TABLE tasks ADD COLUMN requirements_json JSONB NOT NULL DEFAULT '[]'::jsonb;
