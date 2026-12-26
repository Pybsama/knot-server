package impl;

import iface.TokenCheck;

public class Gate {
    public boolean openGate(TokenCheck check, String token) {
        return check.acceptsToken(token);
    }
}
