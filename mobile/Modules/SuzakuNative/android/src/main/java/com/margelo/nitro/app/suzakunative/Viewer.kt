package com.margelo.nitro.app.suzakunative

import android.graphics.RectF

/** Geometry of a fitted slide, in local pixels. */
internal fun fitMedia(width: Int, height: Int, aspect: Double): RectF? {
  if (width <= 0 || height <= 0 || !aspect.isFinite() || aspect <= 0) return null
  val w = minOf(width.toDouble(), height * aspect).toFloat()
  val h = minOf(height.toDouble(), width / aspect).toFloat()
  val x = (width - w) / 2
  val y = (height - h) / 2
  return RectF(x, y, x + w, y + h).takeUnless { it.isEmpty }
}
