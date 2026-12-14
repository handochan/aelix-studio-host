-- Discard connection-only metadata cached by earlier handshake projections.
UPDATE agent_metadata
SET agent_capabilities = json_remove(agent_capabilities, '$._meta."aelix/manualApproval"')
WHERE CASE WHEN json_valid(agent_capabilities)
           THEN json_type(agent_capabilities, '$._meta."aelix/manualApproval"') IS NOT NULL
           ELSE 0 END;
