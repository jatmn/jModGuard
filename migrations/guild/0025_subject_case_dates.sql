-- Guild schema 26. Scope a chronological case page to one subject before seeking.
CREATE INDEX guild_cases_subject_date
    ON guild_cases(guild_id,enrollment_id,list_subject,list_date,case_id) WHERE deleted=0;
