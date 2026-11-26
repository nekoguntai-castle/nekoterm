/* Test-only PAM module: asks "Verification code: " (echoed) and accepts 424242. */
#include <security/pam_modules.h>
#include <security/pam_ext.h>
#include <string.h>
#include <stdlib.h>

PAM_EXTERN int pam_sm_authenticate(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    char *resp = NULL;
    int r = pam_prompt(pamh, PAM_PROMPT_ECHO_ON, &resp, "Verification code: ");
    if (r != PAM_SUCCESS || resp == NULL) return PAM_AUTH_ERR;
    int ok = strcmp(resp, "424242") == 0;
    free(resp);
    return ok ? PAM_SUCCESS : PAM_AUTH_ERR;
}
PAM_EXTERN int pam_sm_setcred(pam_handle_t *pamh, int flags, int argc, const char **argv) { return PAM_SUCCESS; }
