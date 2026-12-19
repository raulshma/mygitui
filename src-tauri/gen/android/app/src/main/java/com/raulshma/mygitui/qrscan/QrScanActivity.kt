package com.raulshma.mygitui.qrscan

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Bundle
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import com.google.mlkit.vision.barcode.BarcodeScanning
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.common.InputImage

/**
 * Full-screen QR pairing scanner (Milestone 5, spec Q9/Q52): CameraX
 * preview + ML Kit QR decoding (bundled model, no Play services
 * needed). The first decoded `mygitui://…` value is forwarded to
 * MainActivity as a VIEW deep link — the deep-link plugin delivers
 * it to the frontend pair router, which still requires Host-side
 * approval (Viewer on success). Anything else keeps scanning.
 * CAMERA permission is requested at runtime; denial finishes quietly.
 */
// AppCompatActivity requires an AppCompat descendant theme; the
// manifest uses QrScanTheme (parent Theme.mygitui). The platform
// Theme.Black.NoTitleBar.Fullscreen crashed setContentView
// (device-verified IllegalStateException).
class QrScanActivity : AppCompatActivity() {

  private var handled = false

  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    if (ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) ==
      PackageManager.PERMISSION_GRANTED
    ) {
      startCamera()
    } else {
      ActivityCompat.requestPermissions(
        this,
        arrayOf(Manifest.permission.CAMERA),
        REQUEST_CAMERA,
      )
    }
  }

  override fun onRequestPermissionsResult(
    requestCode: Int,
    permissions: Array<out String>,
    grantResults: IntArray,
  ) {
    super.onRequestPermissionsResult(requestCode, permissions, grantResults)
    if (requestCode == REQUEST_CAMERA) {
      if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
        startCamera()
      } else {
        Toast.makeText(this, "Camera permission denied", Toast.LENGTH_SHORT).show()
        finish()
      }
    }
  }

  private fun startCamera() {
    val previewView = PreviewView(this)
    setContentView(previewView)

    val scanner = BarcodeScanning.getClient(
      com.google.mlkit.vision.barcode.BarcodeScannerOptions.Builder()
        .setBarcodeFormats(Barcode.FORMAT_QR_CODE)
        .build(),
    )
    val analysis = ImageAnalysis.Builder()
      .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
      .build()
    analysis.setAnalyzer(ContextCompat.getMainExecutor(this)) { proxy ->
      analyze(proxy, scanner)
    }

    val provider = ProcessCameraProvider.getInstance(this)
    provider.addListener({
      val cameraProvider = provider.get()
      cameraProvider.unbindAll()
      cameraProvider.bindToLifecycle(
        this,
        CameraSelector.DEFAULT_BACK_CAMERA,
        Preview.Builder().build().also { it.setSurfaceProvider(previewView.surfaceProvider) },
        analysis,
      )
    }, ContextCompat.getMainExecutor(this))
  }

  private fun analyze(
    proxy: ImageProxy,
    scanner: com.google.mlkit.vision.barcode.BarcodeScanner,
  ) {
    val mediaImage = proxy.image
    if (mediaImage == null) {
      proxy.close()
      return
    }
    val image = InputImage.fromMediaImage(mediaImage, proxy.imageInfo.rotationDegrees)
    scanner.process(image)
      .addOnSuccessListener { barcodes ->
        if (handled) return@addOnSuccessListener
        val payload = barcodes.firstOrNull()?.rawValue
        if (payload != null && payload.startsWith("mygitui://")) {
          handled = true
          openPayload(payload)
        }
      }
      .addOnCompleteListener { proxy.close() }
  }

  private fun openPayload(payload: String) {
    val intent = Intent(Intent.ACTION_VIEW, Uri.parse(payload)).apply {
      flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP
      setClass(this@QrScanActivity, Class.forName("com.raulshma.mygitui.MainActivity"))
    }
    startActivity(intent)
    finish()
  }

  companion object {
    private const val REQUEST_CAMERA = 9411
  }
}
