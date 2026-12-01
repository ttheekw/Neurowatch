BEGIN TRANSACTION;
CREATE TABLE "events" (
                 id           INTEGER PRIMARY KEY,
                 ts           INTEGER NOT NULL,
                 end_ts       INTEGER,
                 last_ts      INTEGER,
                 camera_id    TEXT,
                 event_type   TEXT    NOT NULL,
                 source       TEXT    NOT NULL DEFAULT 'system',
                 topic        TEXT,
                 score        REAL,
                 zones        TEXT,
                 bbox         TEXT,
                 thumbnail    TEXT,
                 detail       TEXT,
                 acknowledged INTEGER NOT NULL DEFAULT 0,
                 metadata     TEXT    DEFAULT '{}'
             , kept INTEGER NOT NULL DEFAULT 0, detection INTEGER NOT NULL DEFAULT 0);
INSERT INTO "events" VALUES(1,1796122528824,1796122528824,1796122528824,NULL,'backend_started','system',NULL,NULL,NULL,NULL,NULL,'NeuroWatch 0.2.1',0,'{}',0,0);
INSERT INTO "events" VALUES(2,1796122533825,1796122593825,1796122593825,NULL,'disk_low','system',NULL,NULL,NULL,NULL,NULL,'1.5 GB free on @REC@',0,'{}',0,0);
CREATE TABLE schema_version (version INTEGER PRIMARY KEY);
INSERT INTO "schema_version" VALUES(2);
INSERT INTO "schema_version" VALUES(4);
INSERT INTO "schema_version" VALUES(5);
INSERT INTO "schema_version" VALUES(6);
INSERT INTO "schema_version" VALUES(7);
INSERT INTO "schema_version" VALUES(8);
INSERT INTO "schema_version" VALUES(9);
INSERT INTO "schema_version" VALUES(10);
INSERT INTO "schema_version" VALUES(11);
INSERT INTO "schema_version" VALUES(12);
CREATE TABLE segments (
             id           INTEGER PRIMARY KEY AUTOINCREMENT,
             camera_id    TEXT    NOT NULL,
             start_ts     INTEGER NOT NULL,
             end_ts       INTEGER,
             path         TEXT    NOT NULL,
             size_bytes   INTEGER DEFAULT 0
         , local_deleted INTEGER NOT NULL DEFAULT 0, timing_exact INTEGER NOT NULL DEFAULT 0, has_event INTEGER NOT NULL DEFAULT 0, event_retention_eligible INTEGER NOT NULL DEFAULT 0, tier TEXT NOT NULL DEFAULT 'local');
INSERT INTO "segments" VALUES(1,'cam0',1796122529066,1796122589066,'@REC@/cam0/2026-12-01/cam0_1796122529066_0_00000.mkv',233397,0,1,0,0,'local');
INSERT INTO "segments" VALUES(2,'cam0',1796122589066,1796122590333,'@REC@/cam0/2026-12-01/cam0_1796122529066_0_00001.mkv',4951,0,1,0,0,'local');
CREATE INDEX idx_segments_cam_ts ON segments (camera_id, start_ts);
CREATE INDEX idx_segments_path ON segments (path);
CREATE INDEX idx_events_cam_ts ON events (camera_id, ts);
CREATE INDEX idx_events_ts     ON events (ts);
CREATE INDEX idx_segments_event_priority ON segments(has_event,start_ts,id) WHERE local_deleted=0;
CREATE INDEX idx_segments_event_trim ON segments(camera_id,end_ts,start_ts,id) WHERE local_deleted=0 AND event_retention_eligible=1 AND has_event=0 AND timing_exact>0;
CREATE INDEX idx_events_kept ON events(camera_id, ts) WHERE kept=1;
CREATE INDEX idx_segments_tier ON segments(tier, start_ts, id) WHERE local_deleted=0;
DELETE FROM "sqlite_sequence";
INSERT INTO "sqlite_sequence" VALUES('segments',2);
COMMIT;
