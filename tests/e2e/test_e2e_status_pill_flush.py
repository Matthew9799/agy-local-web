"""Regression: the Review/Auto pill's right edge must be flush with the
status cluster's curved white border (its right edge).

The cluster previously padded 9px on the right, leaving a visible gap between
the pill and the cluster's border. With the cluster's right padding removed,
the pill's outer border-right coincides with the cluster's border-right.
"""
from __future__ import annotations


def _measure_pill_flush(page):
    return page.evaluate(
        """() => {
          const cluster = document.querySelector('.status-cluster');
          const pill = document.getElementById('approval-mode-pill');
          if (!cluster || !pill) return null;
          const cs = getComputedStyle(cluster);
          return {
            clusterPaddingRight: parseFloat(cs.paddingRight),
            clusterRight: cluster.getBoundingClientRect().right,
            pillRight: pill.getBoundingClientRect().right,
            pillBorderRight: parseFloat(getComputedStyle(pill).borderRightWidth),
            delta: cluster.getBoundingClientRect().right - pill.getBoundingClientRect().right,
          };
        }"""
    )


def test_mode_pill_right_edge_flush_with_cluster_border(page):
    """Pill right edge == cluster right edge (within 1px)."""
    page.wait_for_timeout(400)
    m = _measure_pill_flush(page)
    assert m is not None, "status cluster and approval-mode pill must be present"
    assert m["clusterPaddingRight"] == 0, (
        f"status-cluster right padding must be 0 so the pill sits flush; got {m['clusterPaddingRight']}px"
    )
    assert abs(m["delta"]) <= 1, (
        f"pill right edge ({m['pillRight']}px) must be flush with the cluster border "
        f"({m['clusterRight']}px); delta {m['delta']}px"
    )
