-- Removes the new-app world entirely (its schema and every row in it). The
-- real world (`public`) is untouched apart from the sessions.realm column.
DROP FUNCTION IF EXISTS public.newapp_wipe();
DROP FUNCTION IF EXISTS public.newapp_copy_user(uuid);
DROP FUNCTION IF EXISTS public.newapp_ensure_schema();
DROP FUNCTION IF EXISTS public.newapp_shared_tables();
DROP SCHEMA IF EXISTS newapp CASCADE;
ALTER TABLE sessions DROP COLUMN IF EXISTS realm;
