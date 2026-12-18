WITH batch AS MATERIALIZED (
    SELECT sequence,event_id,digest,bundle,feedback::jsonb AS ack,data_record
    FROM observation_tier2_event
    WHERE workspace=$1 AND control_epoch=$2 AND channel=$3 AND producer_id=$4
      AND producer_epoch=$5 AND stream_id=$6
      AND sequence >= $10::text::numeric
    ORDER BY sequence LIMIT $8
), copied AS (
    INSERT INTO observation_tier2_receipt
        (receipt_stream_id,sequence,event_id,digest,bundle,contiguous,content_ack,data_record)
    SELECT $7,sequence,event_id,
        CASE WHEN digest ~ '^sha256:[0-9a-f]{64}$' THEN decode(substr(digest,8),'hex') END,
        bundle,
        -- Keep the original per-event checkpoint. Reject an unexpected v1
        -- identity, version or feedback shape via the NOT NULL constraint.
        CASE WHEN jsonb_typeof(ack->'highest_contiguous_sequence')='number'
                   AND ack->>'highest_contiguous_sequence' ~ '^(0|[1-9][0-9]*)$'
                   AND ack - 'content_acknowledgement' - 'highest_contiguous_sequence' =
                       jsonb_build_object('schema_version',$9::text,
                           'identity', jsonb_build_object('channel',$3::text,'producer_id',$4::text,
                               'producer_epoch',$5::text,'stream_id',$6::text),
                           'highest_accounted_sequence',sequence)
             THEN (ack->>'highest_contiguous_sequence')::numeric END,
        NULLIF(ack->'content_acknowledgement','null'::jsonb)::text,data_record
    FROM batch
    RETURNING sequence
), retired AS (
    DELETE FROM observation_tier2_event
    WHERE workspace=$1 AND control_epoch=$2 AND channel=$3 AND producer_id=$4
      AND producer_epoch=$5 AND stream_id=$6
      AND sequence=ANY(ARRAY(SELECT sequence FROM copied))
    RETURNING sequence
)
INSERT INTO observation_tier2_receipt_compaction AS p
    (workspace,control_epoch,channel,producer_id,producer_epoch,stream_id,sequence,moved)
SELECT $1,$2,$3,$4,$5,$6,max(sequence),count(*) FROM retired HAVING count(*)>0
ON CONFLICT(workspace,control_epoch) DO UPDATE SET
    (channel,producer_id,producer_epoch,stream_id,sequence,moved) =
    (excluded.channel,excluded.producer_id,excluded.producer_epoch,excluded.stream_id,
     excluded.sequence,p.moved+excluded.moved)
