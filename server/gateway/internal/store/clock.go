package store

import (
	"context"

	"github.com/jackc/pgx/v5"
)

// How far a desktop's clock may be from ours before a time it reports is not believed.
// It has to cover a slow request as well as ordinary drift.
const clockSkew = "2 minutes"

// How long a heartbeat's measurement of the clock speaks for the calls that arrive after
// it. Heartbeats are 30 seconds apart, so an older one means that the desktop has been
// offline, and nothing is known about its clock now.
const clockMeasured = "10 minutes"

// MarkWrongClockTx records in calls.clock_fault that a call's start time cannot be right,
// if anything we know proves it. See migration 0011.
//
// Never marked for being old: a desktop that was offline for days uploads real calls that
// are days old. Nor by a heartbeat once the call has ended: that measures the clock of
// today, and the call may have been sent days ago. The audio is kept and transcribed whatever this finds.
func MarkWrongClockTx(ctx context.Context, tx pgx.Tx, callUUID string) error {
	_, err := tx.Exec(ctx,
		`WITH proof AS (
		   SELECT c.id, CASE
		     WHEN c.started_at > c.created_at + $2::interval
		       OR EXISTS (SELECT 1 FROM media_segments m
		                   WHERE m.call_id = c.id
		                     AND c.started_at + (LEAST(m.timestamp_ms, 86400000) + m.duration_ms) * interval '1 millisecond'
		                         > m.received_at + $2::interval)     THEN 'future'
		     WHEN c.started_at < d.enrolled_at - $2::interval        THEN 'before_enrolment'
		     WHEN abs(d.clock_offset_ms) * interval '1 millisecond' > $2::interval
		      AND d.clock_checked_at > now() - $3::interval
		      AND c.ended_at IS NULL                                 THEN 'device_clock'
		   END AS fault
		     FROM calls c JOIN devices d ON d.id = c.device_id
		    WHERE c.id = $1 AND c.clock_fault IS NULL
		 )
		 UPDATE calls c SET clock_fault = proof.fault
		   FROM proof WHERE proof.id = c.id AND proof.fault IS NOT NULL`,
		callUUID, clockSkew, clockMeasured)
	return err
}
