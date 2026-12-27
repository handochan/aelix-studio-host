-- The Aelix profile that conversations of an assistant start under, as JSON
-- {name, scope, revision} (handochan/aelix-studio#146). NULL means none.
--
-- A Host without this migration refuses the database. That is intended: it
-- would start an assistant that a profile restricts as plain Aelix.
ALTER TABLE assistant_definitions ADD COLUMN aelix_profile TEXT;
