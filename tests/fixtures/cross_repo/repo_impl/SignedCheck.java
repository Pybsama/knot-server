package impl;

import iface.TokenCheck;

public class SignedCheck implements TokenCheck {
    @Override
    public boolean acceptsToken(String token) {
        return token.contains(".");
    }
}
