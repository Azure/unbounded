// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

// Package tui renders an interactive ANSI single-node GPU pre-certification TUI
// (using golang.org/x/term) as well as clean non-TTY console output and
// scorecards for certify.
package tui

import (
	"fmt"
	"io"
	"os"
	"slices"
	"strings"

	"github.com/fatih/color"
	"golang.org/x/term"

	"github.com/Azure/unbounded/cmd/certify/internal/host"
	"github.com/Azure/unbounded/cmd/certify/internal/suite"
)

var spinnerFrames = []string{"⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"}

// SuiteChoice describes an embedded single-node suite in the interactive launcher.
type SuiteChoice struct {
	Name            string
	DisplayName     string
	PresoakEstimate string
	FullEstimate    string
	Summary         string
	PresoakStages   []string
	FullStages      []string
}

// LaunchConfig captures the interactive TUI launcher selections.
type LaunchConfig struct {
	Suite      string
	Profile    string
	SoakMode   string
	GPUs       int
	GPUsSet    bool
	GPUDevices string
	Registry   string
	Enable     []string
	Stages     []string
}

type viewMode int

const (
	viewDetail viewMode = iota
	viewSummary
	viewLogs
)

// IsTTY reports whether f is connected to an interactive terminal.
func IsTTY(f *os.File) bool {
	if f == nil {
		return false
	}

	return term.IsTerminal(int(f.Fd()))
}

func writeOut(w io.Writer, s string) {
	if _, err := io.WriteString(w, s); err != nil {
		return
	}
}

// ConfigureAndSelect opens a full-screen interactive launcher for single-node
// GPU pre-certification where the operator selects the suite, GPU type
// (e.g. gb200, b200, h100), GPU count (e.g. 4, 8), and target devices while
// previewing the exact equivalent CLI command.
func ConfigureAndSelect(
	choices []SuiteChoice,
	inv *host.Inventory,
	engineName string,
	initial LaunchConfig,
) (LaunchConfig, error) {
	if len(choices) == 0 {
		return LaunchConfig{}, fmt.Errorf("no embedded single-node suites available")
	}

	inFD := int(os.Stdin.Fd())

	oldState, err := term.MakeRaw(inFD)
	if err != nil {
		return LaunchConfig{}, fmt.Errorf("enable raw terminal: %w", err)
	}

	defer func() {
		_ = term.Restore(inFD, oldState) //nolint:errcheck // best-effort terminal restore

		writeOut(os.Stdout, "\x1b[?25h\x1b[?1049l")
	}()

	writeOut(os.Stdout, "\x1b[?1049h\x1b[?25l")

	// Build selectable profiles: detected profile first (or auto), then all supported profiles.
	gpuTypes := append([]string{"auto"}, host.SupportedGPUTypes()...)

	typeIdx := 0

	if initial.Profile != "" && !strings.EqualFold(initial.Profile, "auto") {
		if idx := slices.Index(gpuTypes, strings.ToLower(initial.Profile)); idx >= 0 {
			typeIdx = idx
		} else {
			gpuTypes = append(gpuTypes, initial.Profile)
			typeIdx = len(gpuTypes) - 1
		}
	} else if detected, ok := inv.DetectProfile(); ok {
		if idx := slices.Index(gpuTypes, detected.Type); idx >= 0 {
			typeIdx = idx
		}
	}

	// Build selectable device modes ("all" + detected idle subset if some GPUs are busy).
	deviceModes := []string{"all"}

	if inv != nil {
		if idle := inv.IdleDeviceSpec(); idle != "" && len(inv.Apps) > 0 {
			deviceModes = append(deviceModes, idle)
		}
	}

	devIdx := 0

	if initial.GPUDevices != "" && !strings.EqualFold(initial.GPUDevices, "all") {
		if idx := slices.Index(deviceModes, initial.GPUDevices); idx >= 0 {
			devIdx = idx
		} else {
			deviceModes = append(deviceModes, initial.GPUDevices)
			devIdx = len(deviceModes) - 1
		}
	}

	derivedCount := func() int {
		if inv != nil {
			if sel, err := inv.SelectedGPUs(deviceModes[devIdx]); err == nil && len(sel) > 0 {
				return len(sel)
			}
		}

		if gpuTypes[typeIdx] != "auto" {
			if p, err := host.LookupProfile(gpuTypes[typeIdx]); err == nil && p.DefaultGPUs > 0 {
				return p.DefaultGPUs
			}
		}

		if initial.GPUs > 0 {
			return initial.GPUs
		}

		return 4
	}

	gpuCount := derivedCount()
	countOverride := initial.GPUsSet

	if initial.GPUsSet && initial.GPUs > 0 {
		gpuCount = initial.GPUs
	}

	selectedSuite := 0

	if initial.Suite != "" {
		for i, c := range choices {
			if c.Name == initial.Suite {
				selectedSuite = i

				break
			}
		}
	}

	soakModes := []string{suite.SoakPresoak, suite.SoakFull}
	soakIdx := 0

	if strings.EqualFold(initial.SoakMode, suite.SoakFull) {
		soakIdx = 1
	}

	stagesFor := func(c SuiteChoice) ([]string, string) {
		if soakModes[soakIdx] == suite.SoakFull {
			return c.FullStages, c.FullEstimate
		}

		return c.PresoakStages, c.PresoakEstimate
	}

	buildCLICommand := func() string {
		parts := []string{"certify run", "--suite", choices[selectedSuite].Name}
		if gpuTypes[typeIdx] != "auto" {
			parts = append(parts, "--profile", gpuTypes[typeIdx])
		}

		if deviceModes[devIdx] != "all" {
			parts = append(parts, "--gpu-devices", deviceModes[devIdx])
		}

		if countOverride {
			parts = append(parts, "--gpus", fmt.Sprintf("%d", gpuCount))
		}

		if soakModes[soakIdx] == suite.SoakFull {
			parts = append(parts, "--soak", suite.SoakFull)
		}

		if initial.Registry != "" {
			parts = append(parts, "--registry", initial.Registry)
		}

		for _, req := range initial.Enable {
			parts = append(parts, "--enable", req)
		}

		for _, st := range initial.Stages {
			parts = append(parts, "--stage", st)
		}

		return strings.Join(parts, " ")
	}

	render := func() {
		w, h, szErr := term.GetSize(int(os.Stdout.Fd()))
		if szErr != nil || w < 60 || h < 16 {
			w, h = 104, 30
		}

		cBorder := color.New(color.FgHiBlack)
		cTitle := color.New(color.Bold, color.FgHiCyan)
		cBold := color.New(color.Bold, color.FgHiWhite)
		cDim := color.New(color.FgHiBlack)
		cAccent := color.New(color.Bold, color.FgHiYellow)

		var b strings.Builder

		b.WriteString("\x1b[H")

		// Header box explicitly establishing Single-Node GPU Pre-Certification.
		topLine := fmt.Sprintf(" %s  │  %s  │  %s",
			cTitle.Sprint("UNBOUNDED SINGLE-NODE GPU PRE-CERTIFICATION"),
			cBold.Sprint(hostSummary(inv)),
			cDim.Sprint(engineName),
		)
		writeBoxLine(&b, cBorder.Sprint("╭"+strings.Repeat("─", max(2, w-2))+"╮"))
		writeBoxLine(&b, cBorder.Sprint("│")+padRightANSI(truncateANSI(topLine, w-2), w-2)+cBorder.Sprint("│"))
		writeBoxLine(&b, cBorder.Sprint("╰"+strings.Repeat("─", max(2, w-2))+"╯"))

		bodyH := max(8, h-6)
		leftW := min(38, max(28, w*40/100))
		rightW := max(20, w-leftW-3)

		var leftRows []string

		leftRows = append(leftRows, cBold.Sprint(" 1. SINGLE-NODE SUITE"))
		leftRows = append(leftRows, cBorder.Sprint(" "+strings.Repeat("─", max(4, leftW-2))))

		for i, c := range choices {
			prefix := "   "
			nameStyle := color.New(color.FgWhite)

			if i == selectedSuite {
				prefix = color.New(color.Bold, color.FgHiCyan).Sprint(" ▸ ")
				nameStyle = color.New(color.Bold, color.FgHiCyan)
			}

			stList, est := stagesFor(c)
			meta := cDim.Sprintf("%2d stg %5s", len(stList), est)
			nameW := max(10, leftW-16)
			leftRows = append(leftRows, fmt.Sprintf("%s%s %s", prefix, padRightANSI(nameStyle.Sprint(truncate(c.Name, nameW)), nameW), meta))
		}

		leftRows = append(leftRows, "")
		leftRows = append(leftRows, cBold.Sprint(" 2. HARDWARE & SOAK CONFIG"))
		leftRows = append(leftRows, cBorder.Sprint(" "+strings.Repeat("─", max(4, leftW-2))))

		typeLabel := gpuTypes[typeIdx]
		if p, pErr := host.LookupProfile(typeLabel); pErr == nil {
			typeLabel = fmt.Sprintf("%s (%s)", p.Type, p.HostArch)
		}

		soakLabel := "presoak (no thermal)"
		if soakModes[soakIdx] == suite.SoakFull {
			soakLabel = "full (thermal + burn)"
		}

		leftRows = append(leftRows, fmt.Sprintf("  %s Profile : %s", cAccent.Sprint("[p]"), cBold.Sprint(typeLabel)))
		leftRows = append(leftRows, fmt.Sprintf("  %s Devices : %s (%d GPUs)", cAccent.Sprint("[d]"), cBold.Sprint(deviceModes[devIdx]), gpuCount))
		leftRows = append(leftRows, fmt.Sprintf("  %s Soak    : %s", cAccent.Sprint("[m]"), cBold.Sprint(soakLabel)))

		if inv != nil && len(inv.GPUs) > 0 {
			leftRows = append(leftRows, "")
			leftRows = append(leftRows, cBold.Sprint(" DETECTED HOST GPUS"))
			leftRows = append(leftRows, cBorder.Sprint(" "+strings.Repeat("─", max(4, leftW-2))))

			busyByUUID := make(map[string]host.ComputeApp, len(inv.Apps))
			for _, a := range inv.Apps {
				busyByUUID[a.GPUUUID] = a
			}

			for _, g := range inv.GPUs {
				tag := color.New(color.FgGreen).Sprint("idle")
				if app, busy := busyByUUID[g.UUID]; busy {
					tag = color.New(color.FgYellow).Sprintf("busy(%s)", truncate(shortProc(app.ProcessName), 9))
				}

				leftRows = append(leftRows, fmt.Sprintf("  GPU %d %-6s %s", g.Index, shortGPUName(g.Name), tag))
			}
		}

		cur := choices[selectedSuite]
		curStages, curEst := stagesFor(cur)

		var rightRows []string

		rightRows = append(rightRows, cTitle.Sprint(" "+truncate(cur.Name, rightW-1)))
		if cur.Summary != "" {
			for _, line := range wrapText(cur.Summary, max(16, rightW-2)) {
				rightRows = append(rightRows, " "+line)
			}
		}

		rightRows = append(rightRows, cBorder.Sprint(" "+strings.Repeat("─", max(4, rightW-2))))
		rightRows = append(rightRows, cBold.Sprintf(" Stages (%d · %s · est. %s):", len(curStages), soakModes[soakIdx], curEst))

		for i, st := range curStages {
			if len(rightRows) >= bodyH-1 {
				rightRows = append(rightRows, cDim.Sprintf("   … +%d more stages", len(curStages)-i))

				break
			}

			desc := stageDescription(st)
			line := fmt.Sprintf("   %2d. %s", i+1, st)

			if desc != "" && rightW > 46 {
				line = fmt.Sprintf("   %2d. %-20s %s", i+1, truncate(st, 20), cDim.Sprint(truncate(desc, max(8, rightW-29))))
			}

			rightRows = append(rightRows, line)
		}

		for row := range bodyH {
			lt := ""
			if row < len(leftRows) {
				lt = leftRows[row]
			}

			rt := ""
			if row < len(rightRows) {
				rt = rightRows[row]
			}

			writeBoxLine(&b, padRightANSI(truncateANSI(lt, leftW), leftW)+cBorder.Sprint(" │ ")+truncateANSI(rt, rightW))
		}

		// Live CLI command preview bar + keybar
		cmdLine := fmt.Sprintf(" %s %s", cDim.Sprint("CLI:"), color.New(color.FgGreen).Sprint(buildCLICommand()))
		writeBoxLine(&b, cBorder.Sprint(strings.Repeat("─", w)))
		writeBoxLine(&b, truncateANSI(cmdLine, w))
		writeLastLine(&b, cDim.Sprint(truncate(" ↑/↓ suite  ·  p profile  ·  d devices  ·  m soak  ·  Enter start  ·  q quit", w)))
		writeOut(os.Stdout, b.String())
	}

	render()

	buf := make([]byte, 3)

	for {
		n, rErr := os.Stdin.Read(buf)
		if rErr != nil || n == 0 {
			return LaunchConfig{}, fmt.Errorf("canceled")
		}

		switch {
		case buf[0] == 'q' || buf[0] == 3 || (buf[0] == 27 && n == 1):
			return LaunchConfig{}, fmt.Errorf("canceled")
		case buf[0] == '\r' || buf[0] == '\n':
			return LaunchConfig{
				Suite:      choices[selectedSuite].Name,
				Profile:    gpuTypes[typeIdx],
				SoakMode:   soakModes[soakIdx],
				GPUs:       gpuCount,
				GPUsSet:    countOverride,
				GPUDevices: deviceModes[devIdx],
			}, nil
		case buf[0] == 'j' || (n == 3 && buf[0] == 27 && buf[1] == '[' && buf[2] == 'B'):
			selectedSuite = (selectedSuite + 1) % len(choices)
		case buf[0] == 'k' || (n == 3 && buf[0] == 27 && buf[1] == '[' && buf[2] == 'A'):
			selectedSuite = (selectedSuite - 1 + len(choices)) % len(choices)
		case buf[0] == 'p' || buf[0] == 't':
			typeIdx = (typeIdx + 1) % len(gpuTypes)
			countOverride = false
			gpuCount = derivedCount()
		case buf[0] == 'd':
			devIdx = (devIdx + 1) % len(deviceModes)
			countOverride = false
			gpuCount = derivedCount()
		case buf[0] == 'm':
			soakIdx = (soakIdx + 1) % len(soakModes)
		}

		render()
	}
}
