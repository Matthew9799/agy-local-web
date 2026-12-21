"""Regression: the Review/Auto pill must sit flush against the status cluster's
curved white border on top, right, and bottom so the outer curve matches the
pill's curve concentrically (0px gap).
"""
from __future__ import annotations


def _measure_pill_flush(page):
    return page.evaluate(
        """() => {
          const cluster = document.querySelector('.status-cluster');
          const pill = document.getElementById('approval-mode-pill');
          if (!cluster || !pill) return null;
          const cs = getComputedStyle(cluster);
          const cr = cluster.getBoundingClientRect();
          const pr = pill.getBoundingClientRect();
          return {
            clusterPaddingTop: parseFloat(cs.paddingTop),
            clusterPaddingRight: parseFloat(cs.paddingRight),
            clusterPaddingBottom: parseFloat(cs.paddingBottom),
            clusterRight: cr.right,
            pillRight: pr.right,
            pillBorderRight: parseFloat(getComputedStyle(pill).borderRightWidth),
            deltaTop: pr.top - cr.top,
            deltaRight: cr.right - pr.right,
            deltaBottom: cr.bottom - pr.bottom,
            delta: cr.right - pr.right,
          };
        }"""
    )


def test_mode_pill_right_edge_flush_with_cluster_border(page):
    """Pill top/right/bottom edges sit flush with the cluster border (within 1px)."""
    page.wait_for_timeout(400)
    m = _measure_pill_flush(page)
    assert m is not None, "status cluster and approval-mode pill must be present"
    assert m["clusterPaddingTop"] == 0, (
        f"status-cluster top padding must be 0 so the outer curve hugs the pill; got {m['clusterPaddingTop']}px"
    )
    assert m["clusterPaddingRight"] == 0, (
        f"status-cluster right padding must be 0 so the pill sits flush; got {m['clusterPaddingRight']}px"
    )
    assert m["clusterPaddingBottom"] == 0, (
        f"status-cluster bottom padding must be 0 so the outer curve hugs the pill; got {m['clusterPaddingBottom']}px"
    )
    assert abs(m["deltaTop"]) <= 1, (
        f"pill top edge must hug the cluster top border (within 1px); delta {m['deltaTop']}px"
    )
    assert abs(m["deltaRight"]) <= 1, (
        f"pill right edge ({m['pillRight']}px) must be flush with the cluster border "
        f"({m['clusterRight']}px); delta {m['deltaRight']}px"
    )
    assert abs(m["deltaBottom"]) <= 1, (
        f"pill bottom edge must hug the cluster bottom border (within 1px); delta {m['deltaBottom']}px"
    )
