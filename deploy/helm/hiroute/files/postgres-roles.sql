-- This file runs only in the isolated, fresh PostgreSQL initialization server.
CREATE FUNCTION pg_temp.hiroute_password(filename text) RETURNS text
LANGUAGE plpgsql AS $$
DECLARE
    raw_material text := pg_read_file(filename, 0, 65537);
    material text := regexp_replace(raw_material, E'\r?\n$', '');
BEGIN
    IF octet_length(raw_material) > 65536 OR length(material) = 0 OR material ~ E'[\r\n]'
       OR material ~ '^(SCRAM-SHA-256\$|md5[0-9a-f]{32}$)' THEN
        RAISE EXCEPTION 'Invalid role password file';
    END IF;
    RETURN material;
END;
$$;

SELECT format('CREATE ROLE %I LOGIN NOINHERIT NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS PASSWORD %L',
              :'migration', pg_temp.hiroute_password('/run/pg-migration/password')) \gexec
SELECT format('CREATE ROLE %I LOGIN NOINHERIT NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS PASSWORD %L',
              :'runtime', pg_temp.hiroute_password('/run/pg-runtime/password')) \gexec

CREATE DATABASE :"db" OWNER postgres;
REVOKE ALL ON DATABASE :"db" FROM PUBLIC;
GRANT CONNECT ON DATABASE :"db" TO :"migration", :"runtime";

\connect :db
REVOKE ALL ON SCHEMA public FROM PUBLIC;
CREATE SCHEMA :"schema" AUTHORIZATION :"migration";
GRANT USAGE ON SCHEMA :"schema" TO :"runtime";
