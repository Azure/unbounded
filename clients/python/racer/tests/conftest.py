# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
import os
import sys

import pytest

sys.path.insert(0, os.path.dirname(__file__))

from fakeserver import FakeRacer  # noqa: E402

import racer._wire  # noqa: E402

SMALL_PAGE = 4096


@pytest.fixture
def small_pages(monkeypatch):
    monkeypatch.setattr(racer._wire, "PAGE_SIZE", SMALL_PAGE)
    return SMALL_PAGE


@pytest.fixture
def server(tmp_path, small_pages):
    s = FakeRacer(str(tmp_path / "s"))
    yield s
    s.close()
