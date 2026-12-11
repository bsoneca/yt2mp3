// yt2mp3: what to compare, the replay bounds, and the rows.
// The rows under `expect` are run only by spectron's own run.sh; with the binary, read each report.
package spectron

check: #Check & {
	flow: "yt2mp3"
	spec: "yt2mp3.json"
	replay: {depth: 8, interleave: {prefix: 3, suffix: 2}}
	// rule 10: these outside calls may fail before they reach the outside; the job is then as it was, and a re-run decides it.
	// Video.download and Encoder.to_mp3 are not here: their failures are the run's payload (fails, convert_ok), rules 5 and 6.
	faults: {"Video.metadata": after: "retryable", "Fs.exists": after: "retryable", "Fs.publish": after: "retryable"}
	expect: {
		"spec-yt2mp3": {
			check: "spec", program: "spectron/yt2mp3/yt2mp3.json", exit: 0
			contains: ["  outcome_final: HOLDS", "  one_mp3: HOLDS"]
		}
	}
}
