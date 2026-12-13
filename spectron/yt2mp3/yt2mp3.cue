// The yt2mp3 command line tool: `yt2mp3 <url> [--out <file>] [--overwrite] [--max-minutes N] [--retries N]`.
// One invocation is one `job`. It downloads a YouTube video's audio, converts it to mp3 with ffmpeg and writes
// the file. Ctrl-C (`interrupt`) may arrive at any moment.
//
// Written from the tool's specification (below), not from code: the Rust code does not exist yet.
//   1. A URL that is not a YouTube video URL is refused, before any network call.
//   2. A live stream is refused.
//   3. A video longer than --max-minutes is refused; exactly --max-minutes is allowed.
//   4. If the output file exists (written by an earlier job for the same output) and --overwrite is not
//      given, the job is skipped: nothing is written. Two jobs racing for one output end as one after the other.
//      (A file put there by anything else is outside this model.)
//   5. A failed download attempt is retried up to --retries times; when every attempt fails the job fails.
//   6. When ffmpeg fails the job fails.
//   7. Otherwise the mp3 is written exactly once, and the job is done.
//   8. Ctrl-C before the job finishes cancels it: no mp3 is written, no partial file stays.
//   9. A job that finished (done, rejected, skipped, failed, canceled) never changes again.
//  10. A failure reading the video's metadata, checking the output or publishing the mp3 leaves the job as it
//      was: the command errors and running it again decides it (check.cue: faults, retryable).
//  11. A rejected job says why: 1 not a YouTube video URL, 2 a live stream, 3 longer than --max-minutes
//      (`reason`, rules v2). A job that was not rejected has no reason, a canceled one included.
// `flow` is the source; `lowered` is the program the kernel reads (exported to yt2mp3.json).
package spectron

flow: #Flow & {
	// sha256 of the text "yt2mp3" (the field is an identifier of the source text).
	ir: sha256: "35642148f6503c1ff5306570324ef3c62c63b7b29ef4c47b22f7348ce489f837"

	name:  "yt2mp3"
	rules: "v2"

	machines: job: {
		chart: {
			config: {
				initial: "new"
				states: {
					new: on: {
						// rules 1 to 7, tried in order
						run: [
							{target: "rejected", guard: "badUrl", actions: ["whyBadUrl"]},
							{target: "rejected", guard: "isLive", actions: ["whyLive"]},
							{target: "rejected", guard: "tooLong", actions: ["whyTooLong"]},
							{target: "skipped", guard: "outputTaken"},
							{target: "failed", guard: "downloadGaveUp"},
							{target: "failed", guard: "convertFailed"},
							{target: "done", actions: ["writeMp3"]},
						]
						// rule 8
						interrupt: [{target: "canceled"}]
					}
					// rule 9: every outcome refuses both commands. Not `final`, so the replay can still send them.
					for s in ["done", "rejected", "skipped", "failed", "canceled"] {
						(s): meta: ignore: ["run", "interrupt"]
					}
				}
			}
			setup: {
				version: 1
				types: {
					// The invocation: output names the output file (two jobs with the same output write the same file);
					// duration and max_minutes are minutes; url_ok and live come from the URL and the video's metadata.
					// reason (rule 11): why a rejected job was rejected; absent until then.
					context: {type: "object", fields: {
						id: #Int, output: #Int, url_ok: #Bool, live: #Bool, duration: #Int, max_minutes: #Int
						retries: #Int, overwrite: #Bool, reason: #Int
					}}
					input: {type: "object", fields: {
						output: #Int, url_ok: #Bool, live: #Bool, duration: #Int, max_minutes: #Int
						retries: #Int, overwrite: #Bool
					}}
					view: context
					events: {
						// run: the job runs to its end. fails is how many download attempts fail before one succeeds
						// (the network the job meets); convert_ok is whether ffmpeg succeeds.
						run: {tier: "omnishell", payload: {type: "object", fields: {fails: #Int, convert_ok: #Bool}}}
						// interrupt: Ctrl-C
						interrupt: {tier: "omnishell", payload: {type: "object", fields: {}}}
					}
				}
				guards: {
					badUrl:         {reason: "url_ok"}
					isLive:         {reason: "not_live"}
					tooLong:        {reason: "short_enough"}
					outputTaken:    {reason: "output_free"}
					downloadGaveUp: {reason: "download_succeeded"}
					convertFailed:  {reason: "converted"}
				}
			}
		}

		optional: context: ["reason"]

		key:       "id"
		spawnedBy: "outside"

		// an earlier job that wrote the same output file
		reads: done_same_output: {
			of:     "job"
			states: ["done"]
			match: output: "output"
			newest: true
		}

		guards: {
			badUrl:  {spec: {not: {field: "url_ok"}}, note: "the URL is not a YouTube video URL"}
			isLive:  {spec: {field: "live"}, note: "the video is a live stream"}
			tooLong: {spec: {cmp: [">", "duration", "max_minutes"]}, note: "the video is longer than --max-minutes"}
			outputTaken: {
				reads: ["done_same_output"]
				spec: {all: [{not: {field: "overwrite"}}, {exists: "done_same_output"}]}
				note: "an earlier job wrote the output file and --overwrite was not given"
			}
			downloadGaveUp: {spec: {cmp: [">", "$event.fails", "retries"]}, note: "more attempts fail than 1 + --retries allows"}
			convertFailed:  {spec: {not: {event: "convert_ok"}}, note: "ffmpeg failed"}
		}

		actions: {
			writeMp3: [{effect: "write_mp3", payload: {output: "output"}}]
			// rule 11
			whyBadUrl:  [{set: reason: 1}]
			whyLive:    [{set: reason: 2}]
			whyTooLong: [{set: reason: 3}]
		}
	}

	properties: {
		outcome_final: {
			stays: {machine: "job", states: ["done", "rejected", "skipped", "failed", "canceled"]}
			note:  "A finished job never changes: no command moves it out of its outcome (rule 9)."
		}
		one_mp3: {
			effect:  "write_mp3"
			machine: "job"
			max:     1
			note:    "A job writes its mp3 at most once (rule 7)."
		}
	}

	bounds: {
		// two invocations for the same output file: the second must see the first's mp3 (rule 4)
		instances: 2
		contacts:  []
		clock:     [0]
		values: {
			output: [1]
			// max_minutes 10 is the boundary: duration 9 before it, 10 at it (allowed), 11 after it (refused)
			max_minutes: [10]
			duration: [9, 10, 11]
			// retries 3 allows 4 attempts: fails 2 and 3 still succeed, 4 gives up
			retries: [3]
			fails: [2, 3, 4]
		}
	}
}

lowered: #Program & (#Lower & {"flow": flow}).out
