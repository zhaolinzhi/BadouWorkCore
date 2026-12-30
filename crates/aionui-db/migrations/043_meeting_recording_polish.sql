-- 会议录音的 LLM 整理结果。
--
-- 转写（把音频变成文本）与整理（把口语/方言文本变成标准书面中文）是两个阶段：
-- 整理在**全部切片转写完成后**整段执行一次，结果存在录音行上而不是切片行上 ——
-- 逐片整理会切断跨片语句（"……所以我们下个" / "季度再说"）。
--
-- `polish_status` 的取值：
--   pending   等待整理（转写已全部完成，或从未开始）
--   running   正在整理
--   done      整理完成，`polished_text` 有值
--   failed    整理失败，`polished_text` 为空，原始转写照常可用
--
-- 整理是**可选增强**：失败不影响转写结果，前端始终能拿到原文。

ALTER TABLE meeting_recordings ADD COLUMN polished_text TEXT;
ALTER TABLE meeting_recordings ADD COLUMN polish_status TEXT NOT NULL DEFAULT 'pending';
ALTER TABLE meeting_recordings ADD COLUMN polish_error TEXT;
