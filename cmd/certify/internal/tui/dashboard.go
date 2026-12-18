// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package tui

import (
	"cmp"
	"context"
	"fmt"
	"io"
	"os"
	"strings"
	"sync"
	"time"

	"github.com/fatih/color"
	"golang.org/x/term"

	"github.com/Azure/unbounded/cmd/certify/internal/host"
	"github.com/Azure/unbounded/cmd/certify/internal/runner"
	"github.com/Azure/unbounded/cmd/certify/internal/suite"
)

// Dashboard manages live interactive TUI rendering during runner.Run.
type Dashboard struct {
	mu           sync.Mutex
	suite        *suite.CompiledSuite
	inv          *host.Inventory
	engineName   string
	gpuType      string
	gpuDevices   string
	gpuIndices   []int
	telemetry    []host.GPUTelemetry
	startedAt    time.Time
	finishedAt   *time.Time
	runStatus    string
	stages       []runner.StageResult
	logs         [][]string
	selected     int
	active       int
	mode         viewMode
	logScroll    int
	followActive bool
	spinIdx      int
	runDone      bool
	closed       bool
	cancelRun    context.CancelFunc
	stopCh       chan struct{}
	exitCh       chan struct{}
	oldState     *term.State
	inFD         int
	out          io.Writer
}

// NewDashboard creates a TUI dashboard bound to a compiled single-node suite.
func NewDashboard(
	s *suite.CompiledSuite,
	inv *host.Inventory,
	engineName, gpuType, gpuDevices string,
	cancel context.CancelFunc,
) *Dashboard {
	stages := make([]runner.StageResult, len(s.Stages))
	logs := make([][]string, len(s.Stages))

	for i, st := range s.Stages {
		stages[i] = runner.StageResult{
			Name:        st.Name,
			Phase:       st.Phase,
			DisplayName: st.DisplayName,
			Image:       st.Image,
			State:       runner.StatePending,
			Optional:    st.Optional,
		}
	}

	var gpuIndices []int

	if inv != nil {
		if sel, err := inv.SelectedGPUs(gpuDevices); err == nil {
			for _, g := range sel {
				gpuIndices = append(gpuIndices, g.Index)
			}
		}
	}

	return &Dashboard{
		suite:        s,
		inv:          inv,
		engineName:   engineName,
		gpuType:      cmp.Or(gpuType, s.GPUType),
		gpuDevices:   cmp.Or(gpuDevices, "all"),
		gpuIndices:   gpuIndices,
		startedAt:    time.Now(),
		runStatus:    "Running",
		stages:       stages,
		logs:         logs,
		mode:         viewDetail,
		followActive: true,
		cancelRun:    cancel,
		stopCh:       make(chan struct{}),
		exitCh:       make(chan struct{}),
		inFD:         int(os.Stdin.Fd()),
		out:          os.Stdout,
	}
}

// Start switches to the alternate screen and starts keyboard, telemetry, and refresh loops.
func (d *Dashboard) Start() error {
	oldState, err := term.MakeRaw(d.inFD)
	if err != nil {
		return err
	}

	d.oldState = oldState
	writeOut(d.out, "\x1b[?1049h\x1b[?25l")

	d.render()

	go d.refreshLoop()
	go d.telemetryLoop()
	go d.inputLoop()

	return nil
}

func (d *Dashboard) telemetryLoop() {
	if d.inv == nil || d.inv.NvidiaSMI == "" {
		return
	}

	sampleOnce := func() {
		samples, err := host.SampleTelemetry(context.Background(), d.inv.NvidiaSMI, d.gpuIndices)
		if err != nil || len(samples) == 0 {
			return
		}

		d.mu.Lock()
		d.telemetry = samples
		d.mu.Unlock()
	}

	sampleOnce()

	ticker := time.NewTicker(2 * time.Second)
	defer ticker.Stop()

	for {
		select {
		case <-d.stopCh:
			return
		case <-ticker.C:
			d.mu.Lock()
			done := d.runDone
			d.mu.Unlock()

			if done {
				return
			}

			sampleOnce()
		}
	}
}

// MarkFinished updates the dashboard with the final suite verdict. If any stage
// failed, it automatically focuses the first failed stage so the operator sees
// the root failure immediately instead of a passing trailing stage.
func (d *Dashboard) MarkFinished(status string) {
	d.mu.Lock()
	now := time.Now()
	d.finishedAt = &now
	d.runStatus = status
	d.runDone = true
	d.followActive = false

	for i, st := range d.stages {
		if st.State == runner.StateFailed || st.State == runner.StateError {
			d.selected = i
			d.mode = viewDetail

			break
		}
	}

	d.mu.Unlock()

	d.render()
}

// WaitUntilExit blocks until the user dismisses the finished TUI (Enter/q) or
// ctx is canceled.
func (d *Dashboard) WaitUntilExit(ctx context.Context) {
	select {
	case <-d.exitCh:
	case <-ctx.Done():
	}
}

// Stop restores the terminal to its original state.
func (d *Dashboard) Stop() {
	d.mu.Lock()
	alreadyClosed := d.closed
	d.closed = true
	d.mu.Unlock()

	if !alreadyClosed {
		close(d.stopCh)
	}

	if d.oldState != nil {
		_ = term.Restore(d.inFD, d.oldState) //nolint:errcheck // best-effort terminal restore
		d.oldState = nil
	}

	writeOut(d.out, "\x1b[?25h\x1b[?1049l")
}

// HandleEvent processes live callbacks from runner.Run.
func (d *Dashboard) HandleEvent(ev runner.Event) {
	d.mu.Lock()

	switch ev.Kind {
	case runner.EventStageState:
		if ev.StageIndex >= 0 && ev.StageIndex < len(d.stages) {
			d.stages[ev.StageIndex].State = ev.State
			if d.stages[ev.StageIndex].StartedAt == nil {
				now := time.Now().UTC()
				d.stages[ev.StageIndex].StartedAt = &now
			}

			d.active = ev.StageIndex
			if d.followActive {
				d.selected = ev.StageIndex
				d.logScroll = 0
			}
		}

	case runner.EventLogLine:
		if ev.StageIndex >= 0 && ev.StageIndex < len(d.logs) {
			lines := append(d.logs[ev.StageIndex], ev.Line)
			if len(lines) > 500 {
				lines = lines[len(lines)-500:]
			}

			d.logs[ev.StageIndex] = lines
		}

	case runner.EventStageDone:
		if ev.StageIndex >= 0 && ev.StageIndex < len(d.stages) && ev.Result != nil {
			d.stages[ev.StageIndex] = *ev.Result
		}
	}

	d.mu.Unlock()
}

func (d *Dashboard) refreshLoop() {
	ticker := time.NewTicker(120 * time.Millisecond)
	defer ticker.Stop()

	for {
		select {
		case <-d.stopCh:
			return
		case <-ticker.C:
			d.mu.Lock()
			d.spinIdx = (d.spinIdx + 1) % len(spinnerFrames)
			d.mu.Unlock()
			d.render()
		}
	}
}

func (d *Dashboard) inputLoop() {
	buf := make([]byte, 3)

	signalExit := func() {
		select {
		case <-d.exitCh:
		default:
			close(d.exitCh)
		}
	}

	for {
		select {
		case <-d.stopCh:
			return
		default:
		}

		n, err := os.Stdin.Read(buf)
		if err != nil || n == 0 {
			signalExit()

			return
		}

		d.mu.Lock()

		switch {
		case buf[0] == 'q' || buf[0] == 3:
			if d.runDone {
				d.mu.Unlock()
				signalExit()

				return
			}

			if d.cancelRun != nil {
				d.cancelRun()
			}
		case (buf[0] == '\r' || buf[0] == '\n') && d.runDone:
			d.mu.Unlock()
			signalExit()

			return
		case buf[0] == 's' || buf[0] == '\t':
			if d.mode == viewSummary {
				d.mode = viewDetail
			} else {
				d.mode = viewSummary
			}
		case buf[0] == 'l':
			if d.mode == viewLogs {
				d.mode = viewDetail
			} else {
				d.mode = viewLogs
				d.logScroll = 0
			}
		case buf[0] == 'f':
			d.followActive = !d.followActive
			if d.followActive {
				d.selected = d.active
				d.logScroll = 0
			}
		case buf[0] == 'j' || (n == 3 && buf[0] == 27 && buf[1] == '[' && buf[2] == 'B'):
			if d.mode == viewLogs {
				if d.logScroll > 0 {
					d.logScroll--
				}
			} else {
				d.followActive = false
				if d.selected < len(d.stages)-1 {
					d.selected++
					d.logScroll = 0
				}
			}
		case buf[0] == 'k' || (n == 3 && buf[0] == 27 && buf[1] == '[' && buf[2] == 'A'):
			if d.mode == viewLogs {
				d.logScroll++
			} else {
				d.followActive = false
				if d.selected > 0 {
					d.selected--
					d.logScroll = 0
				}
			}
		}

		d.mu.Unlock()
		d.render()
	}
}

func (d *Dashboard) render() {
	d.mu.Lock()
	defer d.mu.Unlock()

	if d.closed {
		return
	}

	w, h, err := term.GetSize(int(os.Stdout.Fd()))
	if err != nil || w < 56 || h < 14 {
		w, h = 104, 30
	}

	completed, passed, failed := 0, 0, 0

	for _, st := range d.stages {
		if isTerminalState(st.State) {
			completed++
		}

		switch st.State {
		case runner.StatePassed:
			passed++
		case runner.StateFailed, runner.StateError:
			failed++
		}
	}

	elapsed := time.Since(d.startedAt)
	if d.finishedAt != nil {
		elapsed = d.finishedAt.Sub(d.startedAt)
	}

	cBorder := color.New(color.FgHiBlack)
	cTitle := color.New(color.Bold, color.FgHiCyan)
	cBold := color.New(color.Bold, color.FgHiWhite)
	cDim := color.New(color.FgHiBlack)

	var b strings.Builder

	b.WriteString("\x1b[H")

	hwTag := gpuSummary(d.inv, d.gpuType, d.gpuDevices)
	header1 := fmt.Sprintf(" %s │ %s │ %s │ %s",
		cTitle.Sprint("SINGLE-NODE PRE-CERT"),
		cBold.Sprint(d.suite.Name),
		hostSummary(d.inv),
		hwTag,
	)

	barWidth := min(22, max(10, w/5))
	filled := 0

	if len(d.stages) > 0 {
		filled = (completed * barWidth) / len(d.stages)
	}

	barColor := color.New(color.FgCyan)
	if d.runStatus == "Passed" {
		barColor = color.New(color.FgGreen)
	} else if d.runStatus == "Failed" || failed > 0 {
		barColor = color.New(color.FgRed)
	}

	bar := barColor.Sprint(strings.Repeat("█", filled)) + cDim.Sprint(strings.Repeat("░", barWidth-filled))
	header2 := fmt.Sprintf(" [%s] %d/%d  %s %s │ %s │ %s │ %s",
		bar, completed, len(d.stages),
		color.New(color.FgGreen).Sprintf("%d✓", passed),
		color.New(color.FgRed).Sprintf("%d✗", failed),
		colorStatus(d.runStatus),
		formatDuration(elapsed),
		cDim.Sprint(d.engineName),
	)

	writeBoxLine(&b, cBorder.Sprint("╭"+strings.Repeat("─", max(2, w-2))+"╮"))
	writeBoxLine(&b, cBorder.Sprint("│")+padRightANSI(truncateANSI(header1, w-2), w-2)+cBorder.Sprint("│"))
	writeBoxLine(&b, cBorder.Sprint("│")+padRightANSI(truncateANSI(header2, w-2), w-2)+cBorder.Sprint("│"))
	writeBoxLine(&b, cBorder.Sprint("╰"+strings.Repeat("─", max(2, w-2))+"╯"))

	bodyH := max(6, h-6)

	switch d.mode {
	case viewSummary:
		rows := d.buildSummaryView(w, bodyH)
		for row := range bodyH {
			line := ""
			if row < len(rows) {
				line = rows[row]
			}

			writeBoxLine(&b, truncateANSI(line, w))
		}
	case viewLogs:
		rows := d.buildFullLogsView(d.stages[d.selected], d.logs[d.selected], w, bodyH)
		for row := range bodyH {
			line := ""
			if row < len(rows) {
				line = rows[row]
			}

			writeBoxLine(&b, truncateANSI(line, w))
		}
	default:
		leftW := min(38, max(26, w*38/100))
		rightW := max(20, w-leftW-3)

		listStart := 0
		visibleStageSlots := max(1, bodyH-2)

		if d.selected >= visibleStageSlots {
			listStart = d.selected - visibleStageSlots + 1
		}

		var leftLines []string

		leftLines = append(leftLines, cBold.Sprintf(" STAGES (%d/%d)", completed, len(d.stages)))
		leftLines = append(leftLines, cBorder.Sprint(" "+strings.Repeat("─", max(4, leftW-2))))

		for i := listStart; i < len(d.stages) && len(leftLines) < bodyH; i++ {
			leftLines = append(leftLines, d.formatStageRow(i, d.stages[i], leftW))
		}

		sel := d.stages[d.selected]
		rightLines := d.buildStageDetailPane(sel, d.logs[d.selected], rightW, bodyH)

		for row := range bodyH {
			leftText := ""
			if row < len(leftLines) {
				leftText = leftLines[row]
			}

			rightText := ""
			if row < len(rightLines) {
				rightText = rightLines[row]
			}

			writeBoxLine(&b, padRightANSI(truncateANSI(leftText, leftW), leftW)+cBorder.Sprint(" │ ")+truncateANSI(rightText, rightW))
		}
	}

	followTag := "off"
	if d.followActive {
		followTag = "on"
	}

	var footer string

	switch {
	case d.mode == viewLogs && d.runDone:
		footer = fmt.Sprintf(" RECENT LOGS (last 500): %s  ·  ↑/↓ scroll  ·  l detail  ·  s scorecard  ·  Enter/q exit", d.stages[d.selected].Name)
	case d.mode == viewLogs:
		footer = fmt.Sprintf(" RECENT LOGS (last 500): %s  ·  ↑/↓ scroll  ·  l detail  ·  s scorecard  ·  q cancel", d.stages[d.selected].Name)
	case d.mode == viewSummary && d.runDone:
		footer = " SCORECARD  ·  ↑/↓ stage  ·  s / Tab detail  ·  l logs  ·  Enter/q exit"
	case d.mode == viewSummary:
		footer = " SCORECARD  ·  ↑/↓ stage  ·  s / Tab detail  ·  l logs  ·  q cancel"
	case d.runDone:
		footer = fmt.Sprintf(" Run %s  ·  ↑/↓ stage  ·  s scorecard  ·  l logs  ·  Enter/q exit", d.runStatus)
	default:
		footer = fmt.Sprintf(" ↑/↓ stage  ·  s scorecard  ·  l logs  ·  f follow(%s)  ·  q cancel", followTag)
	}

	writeBoxLine(&b, cBorder.Sprint(strings.Repeat("─", w)))
	writeLastLine(&b, cDim.Sprint(truncate(footer, w)))

	writeOut(d.out, b.String())
}

func (d *Dashboard) formatStageRow(idx int, st runner.StageResult, maxW int) string {
	cursor := "  "
	nameStyle := color.New(color.FgWhite)

	if idx == d.selected {
		cursor = color.New(color.Bold, color.FgHiCyan).Sprint("▸ ")
		nameStyle = color.New(color.Bold, color.FgHiCyan)
	}

	badge := stateBadge(st.State, spinnerFrames[d.spinIdx])
	dur := stageDuration(st)
	nameMax := max(8, maxW-17)
	name := truncate(st.Name, nameMax)

	return fmt.Sprintf("%s%s %s %6s", cursor, badge, padRightANSI(nameStyle.Sprint(name), nameMax), dur)
}

func (d *Dashboard) buildStageDetailPane(st runner.StageResult, logs []string, maxW, maxH int) []string {
	cBold := color.New(color.Bold, color.FgHiWhite)
	cCyan := color.New(color.FgCyan)
	cDim := color.New(color.FgHiBlack)

	var lines []string

	lines = append(lines, cBold.Sprint(truncate(st.DisplayName, maxW)))

	if desc := stageDescription(st.Name); desc != "" {
		for _, dl := range wrapText(desc, maxW) {
			lines = append(lines, cDim.Sprint(dl))
		}
	}

	lines = append(lines, cDim.Sprint(strings.Repeat("─", min(maxW, 64))))

	verdictLine := fmt.Sprintf("Status:   %s", stateText(st.State))
	if st.Reason != "" {
		verdictLine += "  " + cDim.Sprint("("+st.Reason+")")
	}

	lines = append(lines, verdictLine)
	lines = append(lines, fmt.Sprintf("Duration: %s   %s", stageDuration(st), cDim.Sprint(shortImage(st.Image))))

	// Show live GPU utilization, power, temperature, VRAM, and clock while running.
	if !d.runDone && len(d.telemetry) > 0 {
		lines = append(lines, "")
		lines = append(lines, cCyan.Sprint("Live GPU Activity:"))

		for _, g := range d.telemetry {
			barFill := min(8, max(0, (g.UtilPct*8+50)/100))
			uColor := color.New(color.FgGreen)

			if g.UtilPct >= 80 {
				uColor = color.New(color.FgHiCyan)
			} else if g.UtilPct == 0 {
				uColor = color.New(color.FgHiBlack)
			}

			uBar := uColor.Sprint(strings.Repeat("█", barFill)) + cDim.Sprint(strings.Repeat("░", 8-barFill))
			memUsedGiB := float64(g.MemUsedMiB) / 1024.0
			memTotGiB := float64(g.MemTotMiB) / 1024.0
			lines = append(lines, fmt.Sprintf("  GPU %d [%s] %3d%% │ %4.0fW │ %2dC │ %4.1f/%.0fG │ %4dMHz",
				g.Index, uBar, g.UtilPct, g.PowerW, g.TempC, memUsedGiB, memTotGiB, g.SMClockMHz))
		}
	}

	if len(st.Measurements) > 0 {
		lines = append(lines, "")
		lines = append(lines, cCyan.Sprint("Results:"))

		for _, item := range formatMeasurements(st.Measurements) {
			lines = append(lines, fmt.Sprintf("  %-22s %s", item.label, cBold.Sprint(item.value)))
		}
	}

	if len(st.Assertions) > 0 {
		lines = append(lines, "")
		lines = append(lines, cCyan.Sprint("Checks:"))

		for _, a := range st.Assertions {
			mark := color.New(color.FgGreen).Sprint("✓")
			if !a.Passed {
				mark = color.New(color.FgRed).Sprint("✗")
			}

			msg := a.Name
			if !a.Passed && a.Message != "" {
				msg += ": " + a.Message
			}

			lines = append(lines, "  "+mark+" "+truncate(msg, max(8, maxW-4)))
		}
	}

	// Show only concise meaningful log lines (filter out wide nccl-tests numeric tables
	// and ctr layer progress trees; press 'l' for full raw logs).
	if remaining := maxH - len(lines) - 2; remaining >= 2 {
		filtered := meaningfulLogLines(logs)
		if len(filtered) > 0 {
			lines = append(lines, "")
			lines = append(lines, cCyan.Sprint("Recent Output:")+" "+cDim.Sprint("(press 'l' for full logs)"))

			start := max(0, len(filtered)-remaining)
			for _, fl := range filtered[start:] {
				lines = append(lines, "  "+truncate(fl, max(8, maxW-2)))
			}
		} else if len(logs) > 0 {
			lines = append(lines, "")
			lines = append(lines, cDim.Sprintf("(%d raw log lines captured - press 'l' to view)", len(logs)))
		}
	}

	if len(lines) > maxH {
		lines = lines[:maxH]
	}

	return lines
}

func (d *Dashboard) buildSummaryView(w, maxH int) []string {
	cBold := color.New(color.Bold, color.FgHiWhite)
	cDim := color.New(color.FgHiBlack)

	var lines []string

	lines = append(lines, cBold.Sprint(" SINGLE-NODE PRE-CERTIFICATION SCORECARD"))
	lines = append(lines, cDim.Sprint(" "+strings.Repeat("─", max(4, w-2))))
	lines = append(lines, fmt.Sprintf(" %-22s %-6s %-8s %s", "STAGE", "STATE", "TIME", "HEADLINE RESULT"))
	lines = append(lines, cDim.Sprint(" "+strings.Repeat("─", max(4, w-2))))

	slots := max(1, maxH-len(lines))
	start := 0

	if d.selected >= slots {
		start = d.selected - slots + 1
	}

	for i := start; i < len(d.stages) && len(lines) < maxH; i++ {
		st := d.stages[i]
		prefix := " "

		if i == d.selected {
			prefix = color.New(color.Bold, color.FgHiCyan).Sprint("▸")
		}

		badge := stateBadge(st.State, spinnerFrames[d.spinIdx])
		headline := stageHeadline(st)
		lines = append(lines, fmt.Sprintf("%s%-22s %s  %-7s %s",
			prefix, truncate(st.Name, 22), badge, stageDuration(st), truncate(headline, max(10, w-42))))
	}

	return lines
}

func (d *Dashboard) buildFullLogsView(st runner.StageResult, logs []string, w, maxH int) []string {
	cBold := color.New(color.Bold, color.FgHiWhite)
	cDim := color.New(color.FgHiBlack)

	var lines []string

	lines = append(lines, cBold.Sprintf(" RECENT LOGS (last 500): %s (%s) - %d lines", st.Name, st.State, len(logs)))
	lines = append(lines, cDim.Sprint(" "+strings.Repeat("─", max(4, w-2))))

	slots := max(1, maxH-2)
	end := max(0, len(logs)-d.logScroll)
	start := max(0, end-slots)

	for _, l := range logs[start:end] {
		lines = append(lines, " "+truncate(sanitizeLine(l), max(8, w-2)))
	}

	if len(logs) == 0 {
		lines = append(lines, cDim.Sprint(" (no logs captured yet)"))
	}

	return lines
}
