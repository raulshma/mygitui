package com.raulshma.mygitui.lock

import android.app.Activity
import android.os.Build
import androidx.biometric.BiometricManager
import androidx.biometric.BiometricPrompt
import androidx.core.content.ContextCompat
import androidx.fragment.app.FragmentActivity
import app.tauri.annotation.Command
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin

/**
 * App-lock authentication bridge (Milestone 5, spec Q64): registered
 * from Rust via `register_android_plugin("com.raulshma.mygitui.lock",
 * "LockPlugin")`. `authenticate` shows the system biometric prompt
 * (weak biometric OR device credential where the OS supports it) and
 * resolves with the outcome — never rejects, so the frontend treats
 * unavailable/error as a plain `authenticated:false` (plus `code` /
 * `unavailable` detail). The activity gate itself lives frontend-side
 * (pref + resume-after-background), keeping this bridge stateless.
 */
@TauriPlugin
class LockPlugin(private val activity: Activity) : Plugin(activity) {

  @Command
  fun authenticate(invoke: Invoke) {
    val fragmentActivity = activity as? FragmentActivity
    if (fragmentActivity == null) {
      resolveResult(invoke, authenticated = false, unavailable = true, code = -1,
        error = "host activity is not a fragment activity")
      return
    }

    val authenticators = authenticators()
    val can = BiometricManager.from(activity).canAuthenticate(authenticators)
    if (can != BiometricManager.BIOMETRIC_SUCCESS) {
      resolveResult(
        invoke,
        authenticated = false,
        unavailable = true,
        code = can,
        error = "no biometric or device credential available",
      )
      return
    }

    // BiometricPrompt must be shown on the main thread; Tauri plugin
    // commands run on a background thread and an uncaught throw there
    // leaves the invoke unsettled forever (device-verified hang).
    activity.runOnUiThread {
      try {
        showPrompt(fragmentActivity, invoke, authenticators)
      } catch (e: Exception) {
        resolveResult(invoke, authenticated = false, unavailable = true, code = -1,
          error = "biometric prompt failed: ${e.message}")
      }
    }
  }

  private fun showPrompt(
    fragmentActivity: FragmentActivity,
    invoke: Invoke,
    authenticators: Int,
  ) {
    val prompt = BiometricPrompt(
      fragmentActivity,
      ContextCompat.getMainExecutor(fragmentActivity),
      object : BiometricPrompt.AuthenticationCallback() {
        override fun onAuthenticationSucceeded(
          result: BiometricPrompt.AuthenticationResult,
        ) {
          resolveResult(invoke, authenticated = true, unavailable = false, code = 0, error = null)
        }

        override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
          // Includes user cancel (13) / negative button (5): resolve, do
          // not reject — the lock screen stays up and offers a retry.
          resolveResult(
            invoke,
            authenticated = false,
            unavailable = false,
            code = errorCode,
            error = errString.toString(),
          )
        }

        override fun onAuthenticationFailed() {
          // Single attempt rejected; the prompt stays open for a retry.
        }
      },
    )

    val builder = BiometricPrompt.PromptInfo.Builder()
      .setTitle("Unlock mygitui")
      .setSubtitle("Authenticate to continue on this device")
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
      builder.setAllowedAuthenticators(authenticators)
    } else {
      // API 29: device-credential auth needs the deprecated path; fall
      // back to biometric-only with an explicit cancel button.
      builder.setNegativeButtonText("Cancel")
    }
    prompt.authenticate(builder.build())
  }

  private fun authenticators(): Int =
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
      BiometricManager.Authenticators.BIOMETRIC_WEAK or
        BiometricManager.Authenticators.DEVICE_CREDENTIAL
    } else {
      BiometricManager.Authenticators.BIOMETRIC_WEAK
    }

  private fun resolveResult(
    invoke: Invoke,
    authenticated: Boolean,
    unavailable: Boolean,
    code: Int,
    error: String?,
  ) {
    val ret = JSObject()
    ret.put("authenticated", authenticated)
    ret.put("unavailable", unavailable)
    ret.put("code", code)
    ret.put("error", error)
    invoke.resolve(ret)
  }
}
