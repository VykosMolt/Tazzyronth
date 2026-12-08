package dev.tazzyronth;

import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Objects;

/**
 * Proxy endpoint descriptor and remote-DNS-only registry for Tazzyronth's fail-closed gateway.
 */
public final class TazzyProxyEndpoint {
   private static final Map<ProxyEndpoint, Boolean> REMOTE_DNS_ONLY_ENDPOINTS =
      Collections.synchronizedMap(new LinkedHashMap<>(32, 0.75F, true) {
         @Override
         protected boolean removeEldestEntry(Map.Entry<ProxyEndpoint, Boolean> eldest) {
            return this.size() > 128;
         }
      });

   private TazzyProxyEndpoint() {
   }

   public static ProxyEndpoint markRemoteDnsOnly(ProxyEndpoint endpoint) {
      if (endpoint != null) {
         REMOTE_DNS_ONLY_ENDPOINTS.put(endpoint, Boolean.TRUE);
      }
      return endpoint;
   }

   public static boolean isRemoteDnsOnly(ProxyEndpoint endpoint) {
      return endpoint != null && Boolean.TRUE.equals(REMOTE_DNS_ONLY_ENDPOINTS.get(endpoint));
   }

   public record ProxyEndpoint(TazzyProxyType type, String host, int port, String username, String password) {
      public ProxyEndpoint(TazzyProxyType type, String host, int port, String username, String password) {
         Objects.requireNonNull(type, "type");
         if (host == null || host.isBlank() || port < 1 || port > 65535) {
            throw new IllegalArgumentException("Invalid proxy endpoint");
         }
         this.type = type;
         this.host = host;
         this.port = port;
         this.username = username == null ? "" : username;
         this.password = password == null ? "" : password;
      }

      public boolean remoteDnsOnly() {
         return TazzyProxyEndpoint.isRemoteDnsOnly(this);
      }

      @Override
      public String toString() {
         return "Tazzyronth proxy route";
      }
   }
}
