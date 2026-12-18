analysis_members AS (
 SELECT workspace,control_epoch,scope_id,source_epoch,
        session_id,anchor_id,predecessor,gap,edge_versions
 FROM observation_analysis_epoch_member
 WHERE workspace=$1 AND control_epoch=$2 AND scope_id=$3
),
